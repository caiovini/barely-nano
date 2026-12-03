use std::str::FromStr;

use rsnano_core::{
    Account, Amount, Block, BlockHash, Difficulty, DifficultyV1, Link, PrivateKey, PublicKey,
    Root, StateBlockArgs, WorkNonce, DEV_GENESIS_KEY,
};
use rsnano_ledger::DEV_GENESIS_BLOCK;
use rsnano_work::WorkThresholds;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Chained,
    Change,
}

impl FromStr for Strategy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "chained" => Ok(Self::Chained),
            "change" => Ok(Self::Change),
            other => Err(format!(
                "Invalid strategy '{}' (expected 'chained' or 'change')",
                other
            )),
        }
    }
}

pub struct BlockBatch {
    pub blocks: Vec<Block>,
}

#[derive(Clone)]
pub struct AccountTrack {
    pub key: PrivateKey,
    pub frontier: BlockHash,
    pub balance: Amount,
    pub representative: PublicKey,
    pub is_open: bool,
}

pub struct BlockGenerator {
    current_frontier: BlockHash,
    current_balance: Amount,
    genesis_key: PrivateKey,
    dev_threshold: u64,
    accounts: Vec<AccountTrack>,
    round_robin_idx: usize,
    open_amount: Amount,
}

impl Default for BlockGenerator {
    fn default() -> Self {
        Self::new(WorkThresholds::publish_dev().threshold_base())
    }
}

impl BlockGenerator {
    pub fn new(dev_threshold: u64) -> Self {
        Self {
            current_frontier: DEV_GENESIS_BLOCK.hash(),
            current_balance: Amount::MAX,
            genesis_key: DEV_GENESIS_KEY.clone(),
            dev_threshold,
            accounts: Vec::new(),
            round_robin_idx: 0,
            open_amount: Amount::raw(1_000_000_000_000_000), // 10^15 raw
        }
    }

    pub fn with_zero_pow() -> Self {
        Self::new(0)
    }

    pub fn set_frontier(&mut self, frontier: BlockHash, balance: Amount) {
        self.current_frontier = frontier;
        self.current_balance = balance;
    }

    /// Returns the current frontier hashes of the genesis chain and all open stress accounts.
    pub fn active_frontiers(&self) -> Vec<BlockHash> {
        let mut out = Vec::with_capacity(1 + self.accounts.len());
        if !self.current_frontier.is_zero() {
            out.push(self.current_frontier);
        }
        for acc in &self.accounts {
            if acc.is_open && !acc.frontier.is_zero() {
                out.push(acc.frontier);
            }
        }
        out
    }

    /// Configure generator to distribute stress traffic across multiple accounts.
    /// If num_accounts <= 1, traffic stays on the genesis account.
    pub fn init_accounts(&mut self, num_accounts: usize) {
        self.accounts.clear();
        self.round_robin_idx = 0;
        if num_accounts <= 1 {
            return;
        }

        let seed = rand::random::<u64>();
        for i in 0..num_accounts {
            let key = PrivateKey::from((seed ^ (i as u64)).wrapping_mul(0x9e3779b97f4a7c15) | 1);
            self.accounts.push(AccountTrack {
                representative: key.public_key(),
                key,
                frontier: BlockHash::zero(),
                balance: Amount::zero(),
                is_open: false,
            });
        }
    }

    #[inline]
    pub fn compute_work_internal(dev_threshold: u64, root: &Root) -> WorkNonce {
        if dev_threshold == 0 {
            return WorkNonce::new(0);
        }
        let diff = DifficultyV1::default();
        let mut nonce = rand::random::<u64>();
        loop {
            let work = WorkNonce::new(nonce);
            if diff.get_difficulty(root, work) >= dev_threshold {
                return work;
            }
            nonce = nonce.wrapping_add(1);
        }
    }

    /// Generate a batch of blocks according to the selected strategy and account distribution.
    pub fn generate_batch(&mut self, count: usize, strategy: Strategy) -> BlockBatch {
        let mut blocks = Vec::with_capacity(count);
        let dev_threshold = self.dev_threshold;

        if self.accounts.is_empty() {
            match strategy {
                Strategy::Chained => {
                    for i in 0..count {
                        let send_amount = Amount::raw(1000);
                        self.current_balance = self.current_balance - send_amount;

                        let dest_priv = PrivateKey::from((i as u64) + 1000);
                        let dest_account: Account = dest_priv.account();

                        let root = Root::from(self.current_frontier);
                        let work = Self::compute_work_internal(dev_threshold, &root);

                        let block: Block = StateBlockArgs {
                            key: &self.genesis_key,
                            previous: self.current_frontier,
                            representative: self.genesis_key.public_key(),
                            balance: self.current_balance,
                            link: dest_account.into(),
                            work,
                        }
                        .into();

                        self.current_frontier = block.hash();
                        blocks.push(block);
                    }
                }
                Strategy::Change => {
                    for i in 0..count {
                        let rep = PublicKey::from((i as u64) + 1);
                        let root = Root::from(self.current_frontier);
                        let work = Self::compute_work_internal(dev_threshold, &root);

                        let block: Block = StateBlockArgs {
                            key: &self.genesis_key,
                            previous: self.current_frontier,
                            representative: rep,
                            balance: self.current_balance,
                            link: Link::zero(),
                            work,
                        }
                        .into();

                        self.current_frontier = block.hash();
                        blocks.push(block);
                    }
                }
            }
        } else {
            let mut remaining = count;

            for acc in self.accounts.iter_mut() {
                if !acc.is_open && remaining >= 2 {
                    self.current_balance = self.current_balance - self.open_amount;
                    let root_gen = Root::from(self.current_frontier);
                    let work_gen = Self::compute_work_internal(dev_threshold, &root_gen);

                    let send_block: Block = StateBlockArgs {
                        key: &self.genesis_key,
                        previous: self.current_frontier,
                        representative: self.genesis_key.public_key(),
                        balance: self.current_balance,
                        link: acc.key.account().into(),
                        work: work_gen,
                    }
                    .into();

                    self.current_frontier = send_block.hash();
                    let send_hash = send_block.hash();
                    blocks.push(send_block);

                    let root_open = Root::from(acc.key.account());
                    let work_open = Self::compute_work_internal(dev_threshold, &root_open);

                    let open_block: Block = StateBlockArgs {
                        key: &acc.key,
                        previous: BlockHash::zero(),
                        representative: acc.representative,
                        balance: self.open_amount,
                        link: send_hash.into(),
                        work: work_open,
                    }
                    .into();

                    acc.frontier = open_block.hash();
                    acc.balance = self.open_amount;
                    acc.is_open = true;
                    blocks.push(open_block);

                    remaining -= 2;
                }
            }

            let num_accounts = self.accounts.len();
            if remaining >= 64 && num_accounts >= 8 && self.accounts.iter().all(|a| a.is_open) {
                let start_rr = self.round_robin_idx;
                self.round_robin_idx += remaining;
                let base_steps = remaining / num_accounts;
                let extra_rem = remaining % num_accounts;
                let start_mod = start_rr % num_accounts;

                let n_threads = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(8)
                    .clamp(1, 32);
                let chunk_size = (num_accounts + n_threads - 1) / n_threads;
                let mut per_acc_blocks: Vec<Vec<Block>> =
                    (0..num_accounts).map(|_| Vec::new()).collect();

                std::thread::scope(|s| {
                    for (chunk_idx, (acc_chunk, out_chunk)) in self
                        .accounts
                        .chunks_mut(chunk_size)
                        .zip(per_acc_blocks.chunks_mut(chunk_size))
                        .enumerate()
                    {
                        let acc_base = chunk_idx * chunk_size;
                        s.spawn(move || {
                            for (local_i, (acc, out_vec)) in
                                acc_chunk.iter_mut().zip(out_chunk.iter_mut()).enumerate()
                            {
                                let acc_idx = acc_base + local_i;
                                let dist = (acc_idx + num_accounts - start_mod) % num_accounts;
                                let steps = base_steps + usize::from(dist < extra_rem);
                                out_vec.reserve_exact(steps);
                                for _ in 0..steps {
                                    match strategy {
                                        Strategy::Chained => {
                                            let send_amount = Amount::raw(1000);
                                            if acc.balance > send_amount {
                                                acc.balance = acc.balance - send_amount;
                                            }
                                            let dest =
                                                PrivateKey::from(rand::random::<u64>()).account();
                                            let root = Root::from(acc.frontier);
                                            let work =
                                                Self::compute_work_internal(dev_threshold, &root);
                                            let block: Block = StateBlockArgs {
                                                key: &acc.key,
                                                previous: acc.frontier,
                                                representative: acc.representative,
                                                balance: acc.balance,
                                                link: dest.into(),
                                                work,
                                            }
                                            .into();
                                            acc.frontier = block.hash();
                                            out_vec.push(block);
                                        }
                                        Strategy::Change => {
                                            let idx = (rand::random::<u64>() & 255).wrapping_add(1);
                                            let mut rep_bytes = [0u8; 32];
                                            rep_bytes[0] = ((idx.wrapping_mul(179)) & 0xFF) as u8;
                                            rep_bytes[24..32].copy_from_slice(&idx.to_be_bytes());
                                            let new_rep = PublicKey::from_bytes(rep_bytes);
                                            acc.representative = new_rep;
                                            let root = Root::from(acc.frontier);
                                            let work =
                                                Self::compute_work_internal(dev_threshold, &root);
                                            let block: Block = StateBlockArgs {
                                                key: &acc.key,
                                                previous: acc.frontier,
                                                representative: new_rep,
                                                balance: acc.balance,
                                                link: Link::zero(),
                                                work,
                                            }
                                            .into();
                                            acc.frontier = block.hash();
                                            out_vec.push(block);
                                        }
                                    }
                                }
                            }
                        });
                    }
                });

                let mut cursors = vec![0usize; num_accounts];
                for p in 0..remaining {
                    let acc_idx = (start_rr + p) % num_accounts;
                    let step_i = cursors[acc_idx];
                    cursors[acc_idx] = step_i + 1;
                    blocks.push(per_acc_blocks[acc_idx][step_i].clone());
                }
                return BlockBatch { blocks };
            }
            for _ in 0..remaining {
                let acc_idx = self.round_robin_idx % num_accounts;
                self.round_robin_idx += 1;

                let acc = &mut self.accounts[acc_idx];
                if !acc.is_open {
                    let send_amount = Amount::raw(1000);
                    self.current_balance = self.current_balance - send_amount;
                    let dest = PrivateKey::from(rand::random::<u64>()).account();
                    let root = Root::from(self.current_frontier);
                    let work = Self::compute_work_internal(dev_threshold, &root);

                    let block: Block = StateBlockArgs {
                        key: &self.genesis_key,
                        previous: self.current_frontier,
                        representative: self.genesis_key.public_key(),
                        balance: self.current_balance,
                        link: dest.into(),
                        work,
                    }
                    .into();

                    self.current_frontier = block.hash();
                    blocks.push(block);
                    continue;
                }

                match strategy {
                    Strategy::Chained => {
                        let send_amount = Amount::raw(1000);
                        if acc.balance > send_amount {
                            acc.balance = acc.balance - send_amount;
                        }
                        let dest = PrivateKey::from(rand::random::<u64>()).account();
                        let root = Root::from(acc.frontier);
                        let work = Self::compute_work_internal(dev_threshold, &root);

                        let block: Block = StateBlockArgs {
                            key: &acc.key,
                            previous: acc.frontier,
                            representative: acc.representative,
                            balance: acc.balance,
                            link: dest.into(),
                            work,
                        }
                        .into();

                        acc.frontier = block.hash();
                        blocks.push(block);
                    }
                    Strategy::Change => {
                        let idx = (rand::random::<u64>() & 255).wrapping_add(1);
                        let mut rep_bytes = [0u8; 32];
                        rep_bytes[0] = ((idx.wrapping_mul(179)) & 0xFF) as u8;
                        rep_bytes[24..32].copy_from_slice(&idx.to_be_bytes());
                        let new_rep = PublicKey::from_bytes(rep_bytes);
                        acc.representative = new_rep;
                        let root = Root::from(acc.frontier);
                        let work = Self::compute_work_internal(dev_threshold, &root);

                        let block: Block = StateBlockArgs {
                            key: &acc.key,
                            previous: acc.frontier,
                            representative: new_rep,
                            balance: acc.balance,
                            link: Link::zero(),
                            work,
                        }
                        .into();

                        acc.frontier = block.hash();
                        blocks.push(block);
                    }
                }
            }
        }

        BlockBatch { blocks }
    }

    #[cfg(test)]
    pub fn generate_chained_sends(&mut self, count: usize) -> BlockBatch {
        self.generate_batch(count, Strategy::Chained)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chained_block_generation() {
        let mut generator = BlockGenerator::with_zero_pow();
        let batch = generator.generate_chained_sends(10);
        assert_eq!(batch.blocks.len(), 10);

        let mut prev = DEV_GENESIS_BLOCK.hash();
        for block in &batch.blocks {
            assert_eq!(block.previous(), prev);
            assert!(block
                .account_field()
                .unwrap()
                .as_key()
                .verify(block.hash().as_bytes(), block.signature())
                .is_ok());
            prev = block.hash();
        }
    }

    #[test]
    fn test_multi_account_generation() {
        let mut generator = BlockGenerator::with_zero_pow();
        generator.init_accounts(5);
        let batch = generator.generate_batch(20, Strategy::Chained);
        assert_eq!(batch.blocks.len(), 20);

        for block in &batch.blocks {
            assert!(block
                .account_field()
                .unwrap()
                .as_key()
                .verify(block.hash().as_bytes(), block.signature())
                .is_ok());
        }

        for i in 0..5 {
            let send = &batch.blocks[i * 2];
            let open = &batch.blocks[i * 2 + 1];

            assert_eq!(open.previous(), BlockHash::zero());
            assert_eq!(open.link_field().unwrap(), send.hash().into());
        }
    }

    #[test]
    fn test_dev_pow_generation() {
        let mut generator = BlockGenerator::default();
        let batch = generator.generate_chained_sends(5);
        let diff = DifficultyV1::default();
        for block in &batch.blocks {
            let root = Root::from(block.previous());
            let d = diff.get_difficulty(&root, block.work());
            assert!(d >= generator.dev_threshold);
        }
    }
}
