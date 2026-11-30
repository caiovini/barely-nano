use alloc::collections::VecDeque;
use alloc::sync::Arc;
use spin::Mutex;
use rsnano_core::Account;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use crate::block_processing::{SIG_STATE_DONE, SIG_STATE_IN_PROGRESS, SIG_STATE_UNCLAIMED};

#[derive(Copy, Clone, PartialEq, Eq)]
#[repr(u8)]
pub enum SignatureResult {
    Unknown = 0,
    Valid = 1,
    Invalid = 2,
}

pub struct SignatureTask {
    pub ctx: Arc<crate::block_processing::BlockContext>,
    pub account: Option<Account>,
}

const MAX_BG_TASKS: usize = 131072;

/// Ed25519 verification lane accounting:
/// [0]=`verify_batch_16` calls, [1]=real (non-padding) lanes in those calls,
/// [2]=`verify_batch_4` calls, [3]=scalar `verify` fallbacks.
/// `[1] / [0]` is the average 16-lane fill; padding lanes are pure wasted A100 work.
pub static VERIFY_PROF: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Runtime switch (`GET /api/verify16?on=0|1`) for the 16-lane `verify_batch_16` path on
/// VLEN=1024 A100 harts. When off, A100 harts use the same 4-lane `verify_batch_4` path as the
/// X100 harts. Both paths implement identical verification semantics (same `s_scalar_accepted`
/// check, same comb/window tables); only throughput differs.
pub static USE_VERIFY16: AtomicBool = AtomicBool::new(true);

#[inline]
fn use_wide_lanes() -> bool {
    USE_VERIFY16.load(Ordering::Relaxed) && rsnano_sha::blake2b::has_vlen_1024()
}

pub struct SignatureChecker {
    tasks: Mutex<VecDeque<SignatureTask>>,
    bg_tasks: Mutex<VecDeque<Arc<crate::block_processing::BlockContext>>>,
    sync_count: AtomicUsize,
    bg_count: AtomicUsize,
    in_flight_count: AtomicUsize,
}

impl SignatureChecker {
    pub fn new() -> Self {
        Self {
            tasks: Mutex::new(VecDeque::with_capacity(512)),
            bg_tasks: Mutex::new(VecDeque::with_capacity(4096)),
            sync_count: AtomicUsize::new(0),
            bg_count: AtomicUsize::new(0),
            in_flight_count: AtomicUsize::new(0),
        }
    }

    pub fn push_batch_front(
        &self,
        items: alloc::vec::Vec<(Arc<crate::block_processing::BlockContext>, Option<Account>)>,
    ) -> alloc::vec::Vec<Arc<crate::block_processing::BlockContext>> {
        let mut out = alloc::vec::Vec::with_capacity(items.len());
        if items.is_empty() {
            return out;
        }
        let mut lock = self.tasks.lock();
        for (ctx, account) in items {
            if ctx.block.is_signature_verified()
                || ctx.sig_state.load(Ordering::Acquire) == SIG_STATE_DONE
            {
                continue;
            }
            if ctx.sig_state.load(Ordering::Acquire) == SIG_STATE_IN_PROGRESS {
                // Already claimed and actively being verified by a background worker hart!
                // Do not enqueue a duplicate task; just wait for it to reach SIG_STATE_DONE.
                out.push(ctx);
                continue;
            }
            lock.push_back(SignatureTask {
                ctx: ctx.clone(),
                account,
            });
            out.push(ctx);
        }
        self.sync_count.store(lock.len(), Ordering::Release);
        out
    }

    #[inline]
    pub fn enqueue_bg(&self, ctx: &Arc<crate::block_processing::BlockContext>) {
        if self.bg_count.load(Ordering::Relaxed) >= MAX_BG_TASKS {
            return;
        }
        if ctx.source == crate::block_processing::BlockSource::Local
            || ctx.block.is_signature_verified()
            || ctx.sig_state.load(Ordering::Relaxed) != SIG_STATE_UNCLAIMED
        {
            return;
        }
        let has_account = ctx
            .block
            .account_field()
            .or(ctx.account)
            .is_some_and(|a| !a.is_zero());
        if !has_account {
            return;
        }
        let mut lock = self.bg_tasks.lock();
        if lock.len() < MAX_BG_TASKS {
            lock.push_back(ctx.clone());
            self.bg_count.store(lock.len(), Ordering::Release);
        }
    }

    pub fn enqueue_bg_batch(&self, ctxs: &[Arc<crate::block_processing::BlockContext>]) {
        if self.bg_count.load(Ordering::Relaxed) >= MAX_BG_TASKS || ctxs.is_empty() {
            return;
        }
        let mut lock = self.bg_tasks.lock();
        for ctx in ctxs {
            Self::enqueue_bg_locked(&mut lock, &self.bg_count, ctx);
        }
        self.bg_count.store(lock.len(), Ordering::Release);
    }

    #[inline]
    pub(crate) fn bg_tasks_lock(
        &self,
    ) -> spin::MutexGuard<'_, VecDeque<Arc<crate::block_processing::BlockContext>>> {
        self.bg_tasks.lock()
    }

    #[inline]
    pub(crate) fn bg_count_atomic(&self) -> &AtomicUsize {
        &self.bg_count
    }

    #[inline]
    pub(crate) fn enqueue_bg_locked(
        lock: &mut VecDeque<Arc<crate::block_processing::BlockContext>>,
        bg_count: &AtomicUsize,
        ctx: &Arc<crate::block_processing::BlockContext>,
    ) {
        if lock.len() >= MAX_BG_TASKS {
            return;
        }
        if ctx.source == crate::block_processing::BlockSource::Local
            || ctx.block.is_signature_verified()
            || ctx.sig_state.load(Ordering::Relaxed) != SIG_STATE_UNCLAIMED
        {
            return;
        }
        let has_account = ctx
            .block
            .account_field()
            .or(ctx.account)
            .is_some_and(|a| !a.is_zero());
        if has_account {
            lock.push_back(ctx.clone());
            bg_count.store(lock.len(), Ordering::Release);
        }
    }

    #[inline]
    pub fn has_sync_tasks(&self) -> bool {
        self.sync_count.load(Ordering::Relaxed) > 0
    }

    #[inline]
    pub fn sync_len(&self) -> usize {
        self.sync_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn bg_len(&self) -> usize {
        self.bg_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn is_empty_relaxed(&self) -> bool {
        self.sync_count.load(Ordering::Relaxed) == 0 && self.bg_count.load(Ordering::Relaxed) == 0
    }

    #[inline]
    pub fn has_pending_work(&self) -> bool {
        self.bg_count.load(Ordering::Relaxed) > 0
            || self.in_flight_count.load(Ordering::Relaxed) > 0
            || self.sync_count.load(Ordering::Relaxed) > 0
    }

    /// Used by Hart 6 (`BlockBatchProcessor`) to verify only synchronous batch tasks.
    pub fn help_verify_sync(&self) -> usize {
        if self.sync_count.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let mut tasks: [Option<SignatureTask>; 4] = [None, None, None, None];
        let mut count = 0;
        {
            let mut lock = self.tasks.lock();
            if lock.is_empty() {
                self.sync_count.store(0, Ordering::Relaxed);
                return 0;
            }
            while count < 4 {
                if let Some(t) = lock.pop_front() {
                    if t.ctx.block.is_signature_verified() {
                        t.ctx.sig_state.store(SIG_STATE_DONE, Ordering::Release);
                        continue;
                    }
                    if t.ctx
                        .sig_state
                        .compare_exchange(
                            SIG_STATE_UNCLAIMED,
                            SIG_STATE_IN_PROGRESS,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err()
                    {
                        continue;
                    }
                    tasks[count] = Some(t);
                    count += 1;
                } else {
                    break;
                }
            }
            self.sync_count.store(lock.len(), Ordering::Relaxed);
        }

        if count == 0 {
            return 0;
        }

        self.verify_tasks_slice(&mut tasks[..count]);
        count
    }

    /// Used by Crypto Worker Harts: drains high-priority synchronous batch tasks first,
    /// and when idle, pre-verifies queued blocks from `bg_tasks`.
    /// On SpacemiT K3 A100 cores (`VLEN=1024`), pops up to 16 tasks per batch (`verify_batch_16`).
    pub fn help_verify(&self) -> usize {
        let batch_cap = if use_wide_lanes() { 16 } else { 4 };

        if self.sync_count.load(Ordering::Relaxed) > 0 {
            let mut tasks: [Option<SignatureTask>; 16] = [const { None }; 16];
            let mut count = 0;
            {
                let mut lock = self.tasks.lock();
                while count < batch_cap {
                    if let Some(t) = lock.pop_front() {
                        if t.ctx.block.is_signature_verified() {
                            t.ctx.sig_state.store(SIG_STATE_DONE, Ordering::Release);
                            continue;
                        }
                        if t.ctx
                            .sig_state
                            .compare_exchange(
                                SIG_STATE_UNCLAIMED,
                                SIG_STATE_IN_PROGRESS,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_err()
                        {
                            continue;
                        }
                        tasks[count] = Some(t);
                        count += 1;
                    } else {
                        break;
                    }
                }
                self.sync_count.store(lock.len(), Ordering::Relaxed);
            }
            // Top up a partial synchronous batch with background tasks so the 16-lane
            // A100 kernel verifies real blocks instead of padding lanes. The extra lanes are
            // blocks that must be verified anyway; claiming is the same `sig_state` CAS.
            if count > 0 && count < batch_cap {
                count = self.pop_bg_into(&mut tasks, count, batch_cap);
            }
            if count > 0 {
                self.in_flight_count.fetch_add(count, Ordering::Relaxed);
                self.verify_tasks_slice(&mut tasks[..count]);
                self.in_flight_count.fetch_sub(count, Ordering::Relaxed);
                return count;
            }
        }

        if self.bg_count.load(Ordering::Relaxed) == 0 {
            return 0;
        }

        let mut tasks: [Option<SignatureTask>; 16] = [const { None }; 16];
        let count = self.pop_bg_into(&mut tasks, 0, batch_cap);

        if count == 0 {
            return 0;
        }

        self.in_flight_count.fetch_add(count, Ordering::Relaxed);
        self.verify_tasks_slice(&mut tasks[..count]);
        self.in_flight_count.fetch_sub(count, Ordering::Relaxed);
        count
    }

    /// Claims up to `cap - count` background tasks into `tasks[count..cap]` (skipping blocks
    /// already verified or claimed by another hart) and returns the new task count.
    fn pop_bg_into(&self, tasks: &mut [Option<SignatureTask>; 16], mut count: usize, cap: usize) -> usize {
        if count >= cap || self.bg_count.load(Ordering::Relaxed) == 0 {
            return count;
        }
        let mut lock = self.bg_tasks.lock();
        if lock.is_empty() {
            self.bg_count.store(0, Ordering::Relaxed);
            return count;
        }
        while count < cap {
            if let Some(ctx) = lock.pop_front() {
                if ctx.block.is_signature_verified() {
                    ctx.sig_state.store(SIG_STATE_DONE, Ordering::Release);
                    continue;
                }
                let account = ctx
                    .block
                    .account_field()
                    .or(ctx.account)
                    .filter(|a| !a.is_zero());
                if account.is_none() {
                    continue;
                }
                if ctx
                    .sig_state
                    .compare_exchange(
                        SIG_STATE_UNCLAIMED,
                        SIG_STATE_IN_PROGRESS,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    continue;
                }
                tasks[count] = Some(SignatureTask { ctx, account });
                count += 1;
            } else {
                break;
            }
        }
        self.bg_count.store(lock.len(), Ordering::Relaxed);
        count
    }

    pub fn try_help_verify(&self) -> bool {
        self.help_verify() > 0
    }

    fn verify_tasks_slice(&self, tasks: &mut [Option<SignatureTask>]) {
        let n_tasks = tasks.len();
        if n_tasks == 16 || (n_tasks >= 2 && use_wide_lanes()) {
            let mut all_have_account = true;
            let mut accounts = [rsnano_core::Account::zero(); 16];
            for i in 0..n_tasks {
                let t = tasks[i].as_ref().unwrap();
                if let Some(acc) = t.account {
                    accounts[i] = acc;
                } else if let Some(acc) = t.ctx.block.account_field() {
                    accounts[i] = acc;
                } else {
                    all_have_account = false;
                    break;
                }
            }

            if all_have_account {
                for i in n_tasks..16 {
                    accounts[i] = accounts[0];
                }
                let keys_val: [rsnano_core::PublicKey; 16] =
                    core::array::from_fn(|i| accounts[i].as_key());
                let keys: [&[u8; 32]; 16] =
                    core::array::from_fn(|i| keys_val[i].as_bytes());
                let hashes: [rsnano_core::BlockHash; 16] = core::array::from_fn(|i| {
                    let src = if i < n_tasks { i } else { 0 };
                    tasks[src].as_ref().unwrap().ctx.block.hash()
                });
                let msgs: [&[u8]; 16] =
                    core::array::from_fn(|i| hashes[i].as_bytes() as &[u8]);
                let sigs_val: [rsnano_core::Signature; 16] = core::array::from_fn(|i| {
                    let src = if i < n_tasks { i } else { 0 };
                    tasks[src].as_ref().unwrap().ctx.block.signature().clone()
                });
                let sigs: [&[u8; 64]; 16] =
                    core::array::from_fn(|i| sigs_val[i].as_bytes());

                let results = rsnano_sha::ed25519::verify_batch_16(keys, msgs, sigs);
                VERIFY_PROF[0].fetch_add(1, Ordering::Relaxed);
                VERIFY_PROF[1].fetch_add(n_tasks as u64, Ordering::Relaxed);
                for i in 0..n_tasks {
                    let t = tasks[i].take().unwrap();
                    if results[i] {
                        t.ctx.block.set_signature_verified(true);
                    }
                    t.ctx.sig_state.store(SIG_STATE_DONE, Ordering::Release);
                }
                return;
            }
        }

        let mut offset = 0;
        while offset + 4 <= tasks.len() {
            let chunk = &mut tasks[offset..offset + 4];
            let mut all_have_account = true;
            let mut accounts = [rsnano_core::Account::zero(); 4];
            for i in 0..4 {
                let t = chunk[i].as_ref().unwrap();
                if let Some(acc) = t.account {
                    accounts[i] = acc;
                } else if let Some(acc) = t.ctx.block.account_field() {
                    accounts[i] = acc;
                } else {
                    all_have_account = false;
                    break;
                }
            }

            if all_have_account {
                let t0 = chunk[0].as_ref().unwrap();
                let t1 = chunk[1].as_ref().unwrap();
                let t2 = chunk[2].as_ref().unwrap();
                let t3 = chunk[3].as_ref().unwrap();

                let keys_val = [
                    accounts[0].as_key(),
                    accounts[1].as_key(),
                    accounts[2].as_key(),
                    accounts[3].as_key(),
                ];
                let keys = [
                    keys_val[0].as_bytes(),
                    keys_val[1].as_bytes(),
                    keys_val[2].as_bytes(),
                    keys_val[3].as_bytes(),
                ];
                let hashes = [
                    t0.ctx.block.hash(),
                    t1.ctx.block.hash(),
                    t2.ctx.block.hash(),
                    t3.ctx.block.hash(),
                ];
                let msgs = [
                    hashes[0].as_bytes() as &[u8],
                    hashes[1].as_bytes() as &[u8],
                    hashes[2].as_bytes() as &[u8],
                    hashes[3].as_bytes() as &[u8],
                ];
                let sigs_val = [
                    t0.ctx.block.signature(),
                    t1.ctx.block.signature(),
                    t2.ctx.block.signature(),
                    t3.ctx.block.signature(),
                ];
                let sigs = [
                    sigs_val[0].as_bytes(),
                    sigs_val[1].as_bytes(),
                    sigs_val[2].as_bytes(),
                    sigs_val[3].as_bytes(),
                ];

                let results = rsnano_sha::ed25519::verify_batch_4(keys, msgs, sigs);
                VERIFY_PROF[2].fetch_add(1, Ordering::Relaxed);
                for i in 0..4 {
                    let t = chunk[i].take().unwrap();
                    if results[i] {
                        t.ctx.block.set_signature_verified(true);
                    }
                    t.ctx.sig_state.store(SIG_STATE_DONE, Ordering::Release);
                }
                offset += 4;
            } else {
                break;
            }
        }

        // Graceful sequential fallback for remaining tasks or invalid accounts
        for opt in tasks[offset..].iter_mut() {
            if let Some(task) = opt.take() {
                let account = if let Some(acc) = task.account {
                    acc
                } else if let Some(acc) = task.ctx.block.account_field() {
                    acc
                } else {
                    task.ctx.sig_state.store(SIG_STATE_DONE, Ordering::Release);
                    continue;
                };

                let valid = task.ctx.block.verify_with_key(&account.as_key()).is_ok();
                VERIFY_PROF[3].fetch_add(1, Ordering::Relaxed);
                if valid {
                    task.ctx.block.set_signature_verified(true);
                }
                task.ctx.sig_state.store(SIG_STATE_DONE, Ordering::Release);
            }
        }
    }

    pub fn total_tasks(&self) -> usize {
        self.tasks.lock().len()
    }
}
