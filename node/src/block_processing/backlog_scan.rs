use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use rsnano_core::{Account, AccountInfo, ConfirmationHeightInfo};
use rsnano_ledger::Ledger;
use rsnano_nullable_clock::SteadyClock;
use rsnano_stats::{StatsCollection, StatsSource};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BacklogScanConfig {
    /// Control if ongoing backlog population is enabled. If not, backlog population can still be triggered by RPC
    pub enabled: bool,

    /// Number of accounts per second to process.
    pub batch_size: usize,

    /// Number of accounts to scan per second
    pub rate_limit: usize,
}

impl Default for BacklogScanConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            batch_size: 2048,
            rate_limit: 20_480,
        }
    }
}

/// Continuously scan the ledger for unconfirmed blocks and activate them
pub struct BacklogScan {
    scan_loop: Option<BacklogScanLoop>,
    stats: Arc<BacklogScanStats>,
    flags: Arc<Mutex<BacklogScanFlags>>,
    next_account: Account,
    disk_next_account: Account,
    disk_pass_found_unconfirmed: bool,
    disk_sweep_pending: bool,
}

impl BacklogScan {
    pub(crate) fn new(
        config: BacklogScanConfig,
        ledger: Arc<Ledger>,
        _clock: Arc<SteadyClock>,
    ) -> Self {
        let stats = Arc::new(BacklogScanStats::default());

        let flags = Arc::new(Mutex::new(BacklogScanFlags {
            stopped: false,
            triggered: false,
        }));

        let disk_sweep_pending = ledger.backlog_count() > 0;
        Self {
            scan_loop: Some(BacklogScanLoop {
                ledger,
                unconfirmed_observers: Vec::new(),
                up_to_date_observers: Vec::new(),
                config,
            }),
            stats,
            flags,
            next_account: Account::zero(),
            disk_next_account: Account::zero(),
            disk_pass_found_unconfirmed: false,
            disk_sweep_pending,
        }
    }

    pub fn on_unconfirmed_found(
        &mut self,
        callback: impl Fn(&[UnconfirmedInfo]) + Send + Sync + 'static,
    ) {
        self.scan_loop_mut()
            .unconfirmed_observers
            .push(Box::new(callback));
    }

    /// Accounts scanned but not activated
    pub fn on_up_to_date(&mut self, callback: impl Fn(&[Account]) + Send + Sync + 'static) {
        self.scan_loop_mut()
            .up_to_date_observers
            .push(Box::new(callback));
    }

    pub fn run_once(&mut self) {
        let mut flags = self.flags.lock();
        if let Some(loop_val) = &self.scan_loop {
            if flags.triggered || loop_val.config.enabled {
                self.stats.looped.fetch_add(1, Ordering::Relaxed);
                flags.triggered = false;

                let ledger = loop_val.ledger.clone();
                let batch_size = loop_val.config.batch_size;

                let next = self.next_account;
                let mut result = BacklogScanLoop::scan_batch(&ledger, next, batch_size);
                self.next_account = if result.done {
                    Account::zero()
                } else {
                    result.next
                };

                // Paced NVMe TABLE_ACCOUNTS fallback whenever the 65,536-account in-RAM
                // UNCONFIRMED_ACCOUNTS index overflowed (or drained while backlog_count > 0).
                // Uses scan-eviction-protected B-Tree iteration (`fetch_page_scan`, ref_count=0)
                // in bounded 256-account slices so hot BufferPool pages are never thrashed.
                const DISK_FALLBACK_BATCH: usize = 256;
                let need_disk_scan = ledger.unconfirmed_accounts_overflowed()
                    || (ledger.backlog_count() > 0
                        && (self.disk_sweep_pending || ledger.tracked_unconfirmed_accounts() == 0));
                if need_disk_scan {
                    let disk_limit = batch_size.min(DISK_FALLBACK_BATCH);
                    let (disk_accounts, disk_last, disk_done) = ledger
                        .store
                        .account
                        .scan_batch(self.disk_next_account, disk_limit);
                    for (account, account_info) in disk_accounts {
                        let conf_info = ledger
                            .store
                            .confirmation_height
                            .get(&account)
                            .unwrap_or_default();
                        if conf_info.height >= account_info.block_count {
                            result.fully_confirmed.push(account);
                        } else {
                            self.disk_pass_found_unconfirmed = true;
                            result.unconfirmed.push(UnconfirmedInfo {
                                account,
                                account_info,
                                conf_info,
                            });
                        }
                    }
                    if disk_done || disk_last == Some(Account::MAX) {
                        self.disk_next_account = Account::zero();
                        if !self.disk_pass_found_unconfirmed || ledger.backlog_count() == 0 {
                            ledger.unconfirmed_accounts_clear_overflow();
                            self.disk_sweep_pending = false;
                        }
                        self.disk_pass_found_unconfirmed = false;
                    } else if let Some(last) = disk_last {
                        self.disk_next_account = last.inc_or_max();
                    }
                }

                if !result.unconfirmed.is_empty() || !result.fully_confirmed.is_empty() {
                    tracing::debug!(
                        "BacklogScan: found {} unconfirmed and {} fully confirmed accounts (next: {})",
                        result.unconfirmed.len(),
                        result.fully_confirmed.len(),
                        result.next.encode_account()
                    );
                    for unconf in &result.unconfirmed {
                        tracing::debug!("  Unconfirmed: {}", unconf.account.encode_account());
                    }
                }
                self.add_stats(&result);
                self.notify_observers(result);
            }
        }
    }

    fn scan_loop_mut(&mut self) -> &mut BacklogScanLoop {
        self.scan_loop
            .as_mut()
            .expect("Cannot modify started backlog scan")
    }

    pub fn start(&mut self) {
        self.trigger();
    }

    pub fn stop(&mut self) {
        let mut lock = self.flags.lock();
        lock.stopped = true;
    }

    /** Manually trigger backlog population */
    pub fn trigger(&self) {
        tracing::debug!("Backlog scan triggered");
        let mut lock = self.flags.lock();
        lock.triggered = true;
    }

    pub fn stats(&self) -> Arc<BacklogScanStats> {
        self.stats.clone()
    }

    fn add_stats(&self, result: &BacklogScanResult) {
        self.stats
            .scanned
            .fetch_add(result.len() as u64, Ordering::Relaxed);

        self.stats
            .activated
            .fetch_add(result.unconfirmed.len() as u64, Ordering::Relaxed);
    }

    fn notify_observers(&self, result: BacklogScanResult) {
        if let Some(loop_val) = &self.scan_loop {
            loop_val.notify_observers(result);
        }
    }
}

impl Drop for BacklogScan {
    fn drop(&mut self) {
        self.stop();
    }
}

struct BacklogScanFlags {
    stopped: bool,
    /** This is a manual trigger, the ongoing backlog population does not use this.
     *  It can be triggered even when backlog population (frontiers confirmation) is disabled. */
    triggered: bool,
}

struct BacklogScanLoop {
    ledger: Arc<Ledger>,
    unconfirmed_observers: Vec<Box<dyn Fn(&[UnconfirmedInfo]) + Send + Sync>>,
    up_to_date_observers: Vec<Box<dyn Fn(&[Account]) + Send + Sync>>,
    config: BacklogScanConfig,
}

impl BacklogScanLoop {
    fn scan_batch(ledger: &Ledger, next: Account, batch_size: usize) -> BacklogScanResult {
        let mut fully_confirmed = ledger.drain_recently_confirmed(batch_size);
        let (candidates, last_acc, done) =
            ledger.unconfirmed_accounts_next_batch(next, batch_size);

        if candidates.is_empty() {
            return BacklogScanResult {
                fully_confirmed,
                unconfirmed: Vec::new(),
                next,
                done: true,
            };
        }

        let mut unconfirmed = Vec::with_capacity(candidates.len());
        for account in candidates {
            let Some(account_info) = ledger.store.account.get(&account) else {
                ledger.unconfirmed_account_resolve_clean(&account, u64::MAX);
                fully_confirmed.push(account);
                continue;
            };
            let conf_info = ledger
                .store
                .confirmation_height
                .get(&account)
                .unwrap_or_default();
            if conf_info.height >= account_info.block_count {
                ledger.unconfirmed_account_resolve_clean(&account, conf_info.height);
                fully_confirmed.push(account);
            } else {
                unconfirmed.push(UnconfirmedInfo {
                    account,
                    account_info,
                    conf_info,
                });
            }
        }

        let next_cursor = match last_acc {
            Some(last) => last.inc_or_max(),
            None => next,
        };

        BacklogScanResult {
            fully_confirmed,
            unconfirmed,
            next: next_cursor,
            done,
        }
    }

    fn notify_observers(&self, result: BacklogScanResult) {
        for observer in &self.up_to_date_observers {
            observer(&result.fully_confirmed);
        }
        for observer in &self.unconfirmed_observers {
            observer(&result.unconfirmed);
        }
    }
}

impl StatsSource for BacklogScan {
    fn collect_stats(&self, result: &mut StatsCollection) {
        self.stats.collect_stats(result);
    }
}

#[derive(Default)]
pub struct BacklogScanResult {
    fully_confirmed: Vec<Account>,
    unconfirmed: Vec<UnconfirmedInfo>,
    next: Account,
    done: bool,
}

impl BacklogScanResult {
    pub fn len(&self) -> usize {
        self.fully_confirmed.len() + self.unconfirmed.len()
    }
}

#[derive(Clone)]
pub struct UnconfirmedInfo {
    pub account: Account,
    pub account_info: AccountInfo,
    pub conf_info: ConfirmationHeightInfo,
}

#[derive(Default)]
pub struct BacklogScanStats {
    looped: AtomicU64,
    scanned: AtomicU64,
    activated: AtomicU64,
}

impl StatsSource for BacklogScanStats {
    fn collect_stats(&self, result: &mut StatsCollection) {
        result.insert("backlog_scan", "loop", self.looped.load(Ordering::Relaxed));
        result.insert(
            "backlog_scan",
            "scanned",
            self.scanned.load(Ordering::Relaxed),
        );
        result.insert(
            "backlog_scan",
            "activated",
            self.activated.load(Ordering::Relaxed),
        );
    }
}

