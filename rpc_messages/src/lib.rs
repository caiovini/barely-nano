#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::string::String;

mod common;
mod ledger;
mod node;
mod utils;
mod wallets;

pub use common::*;
pub use ledger::*;
pub use node::*;
pub use utils::*;
pub use wallets::*;

use serde_derive::{Deserialize, Serialize};

pub type IndexMap<K, V> = indexmap::IndexMap<K, V, hashbrown::hash_map::DefaultHashBuilder>;

#[derive(PartialEq, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RpcCommand {
    AccountInfo(AccountInfoArgs),
    Keepalive(HostWithPortArgs),
    Stop,
    KeyCreate,
    Receive(ReceiveArgs),
    Send(SendArgs),
    WorkPeers,
    WorkPeerAdd(AddressWithPortArgs),
    Telemetry(TelemetryArgs),
    AccountCreate(AccountCreateArgs),
    AccountBalance(AccountBalanceArgs),
    AccountsCreate(AccountsCreateArgs),
    AccountRemove(WalletWithAccountArgs),
    AccountMove(AccountMoveArgs),
    AccountList(WalletRpcMessage),
    AccountRepresentativeSet(AccountRepresentativeSetArgs),
    ActiveDifficulty,
    AccountBlockCount(AccountArg),
    AccountKey(AccountArg),
    AccountGet(KeyArg),
    AccountRepresentative(AccountArg),
    AccountWeight(AccountWeightArgs),
    AvailableSupply,
    BlockAccount(HashRpcMessage),
    BlockConfirm(HashRpcMessage),
    ConfirmationHistory(ConfirmationHistoryArgs),
    BlockCount,
    Uptime,
    FrontierCount,
    ValidateAccountNumber(AccountCandidateArg),
    NanoToRaw(AmountRpcMessage),
    RawToNano(AmountRpcMessage),
    WorkSet(WorkSetArgs),
    WorkGet(WalletWithAccountArgs),
    AccountsFrontiers(AccountsRpcMessage),
    Frontiers(FrontiersArgs),
    PasswordChange(WalletWithPasswordArgs),
    PasswordEnter(WalletWithPasswordArgs),
    PasswordValid(WalletRpcMessage),
    DeterministicKey(DeterministicKeyArgs),
    KeyExpand(KeyExpandArgs),
    Peers(PeersArgs),
    PopulateBacklog,
    Representatives(RepresentativesArgs),
    AccountsRepresentatives(AccountsRpcMessage),
    StatsClear,
    UncheckedClear,
    Unopened(UnopenedArgs),
    NodeId,
    #[serde(alias = "search_pending_all")]
    SearchReceivableAll,
    ReceiveMinimum,
    Stats(StatsArgs),
    Delegators(DelegatorsArgs),
    DelegatorsCount(AccountArg),
    BlockHash(BlockHashArgs),
    AccountsBalances(AccountsBalancesArgs),
    BlockInfo(BlockInfoArgs),
    Blocks(HashesArgs),
    BlocksInfo(BlocksInfoArgs),
    Chain(ChainArgs),
    Successors(ChainArgs),
    ConfirmationActive(ConfirmationActiveArgs),
    ConfirmationQuorum(ConfirmationQuorumArgs),
    WorkValidate(WorkValidateArgs),
    AccountHistory(AccountHistoryArgs),
    Sign(SignArgs),
    Process(ProcessArgs),
    WorkCancel(HashRpcMessage),
    Bootstrap(BootstrapArgs),
    BootstrapAny(BootstrapAnyArgs),
    BootstrapLazy(BootstrapLazyArgs),
    WalletCreate(WalletCreateArgs),
    WalletAdd(WalletAddArgs),
    WalletContains(WalletWithAccountArgs),
    WalletDestroy(WalletRpcMessage),
    WalletLock(WalletRpcMessage),
    WalletLocked(WalletRpcMessage),
    WalletAddWatch(WalletAddWatchArgs),
    WalletRepresentative(WalletRpcMessage),
    WalletWorkGet(WalletRpcMessage),
    WalletFrontiers(WalletRpcMessage),
    WalletInfo(WalletRpcMessage),
    WalletExport(WalletRpcMessage),
    WalletChangeSeed(WalletChangeSeedArgs),
    #[serde(alias = "wallet_pending")]
    WalletReceivable(WalletReceivableArgs),
    WalletRepresentativeSet(WalletRepresentativeSetArgs),
    #[serde(alias = "search_pending")]
    SearchReceivable(WalletRpcMessage),
    WalletRepublish(WalletWithCountArgs),
    WalletBalances(WalletBalancesArgs),
    WalletHistory(WalletHistoryArgs),
    WalletLedger(WalletLedgerArgs),
    #[serde(alias = "accounts_pending")]
    AccountsReceivable(AccountsReceivableArgs),
    #[serde(alias = "pending")]
    Receivable(ReceivableArgs),
    #[serde(alias = "pending_exists")]
    ReceivableExists(ReceivableExistsArgs),
    RepresentativesOnline(RepresentativesOnlineArgs),
    Unchecked(CountArgs),
    UncheckedGet(HashRpcMessage),
    UncheckedKeys(UncheckedKeysArgs),
    ConfirmationInfo(ConfirmationInfoArgs),
    Ledger(LedgerArgs),
    WorkGenerate(WorkGenerateArgs),
    Republish(RepublishArgs),
    BlockCreate(BlockCreateArgs),
    WorkPeersClear,
    Version,
}

pub fn check_error(value: &serde_json::Value) -> Result<(), String> {
    if let Some(serde_json::Value::String(error)) = value.get("error") {
        Err(error.clone())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod openapi_tests {
    #[test]
    fn openapi_spec_covers_all_rpc_commands() {
        let raw = include_str!("../../docs/openapi.json");
        let spec: serde_json::Value =
            serde_json::from_str(raw).expect("docs/openapi.json must be valid JSON");
        assert_eq!(spec["openapi"].as_str(), Some("3.1.0"));

        let mapping = spec["paths"]["/"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"]["discriminator"]["mapping"]
            .as_object()
            .expect("RPC action discriminator mapping missing");

        // Verify all 105 canonical RPC actions + 6 legacy aliases are documented
        let expected_actions = [
            "account_balance", "account_block_count", "account_create", "account_get",
            "account_history", "account_info", "account_key", "account_list", "account_move",
            "account_remove", "account_representative", "account_representative_set",
            "account_weight", "accounts_balances", "accounts_create", "accounts_frontiers",
            "accounts_receivable", "accounts_pending", "accounts_representatives",
            "active_difficulty", "available_supply", "block_account", "block_confirm",
            "block_count", "block_create", "block_hash", "block_info", "blocks", "blocks_info",
            "bootstrap", "bootstrap_any", "bootstrap_lazy", "chain", "confirmation_active",
            "confirmation_history", "confirmation_info", "confirmation_quorum", "delegators",
            "delegators_count", "deterministic_key", "frontier_count", "frontiers", "keepalive",
            "key_create", "key_expand", "ledger", "nano_to_raw", "node_id", "password_change",
            "password_enter", "password_valid", "peers", "populate_backlog", "process",
            "raw_to_nano", "receivable", "pending", "receivable_exists", "pending_exists",
            "receive", "receive_minimum", "representatives", "representatives_online", "republish",
            "search_receivable", "search_pending", "search_receivable_all", "search_pending_all",
            "send", "sign", "stats", "stats_clear", "stop", "successors", "telemetry", "unchecked",
            "unchecked_clear", "unchecked_get", "unchecked_keys", "unopened", "uptime",
            "validate_account_number", "version", "wallet_add", "wallet_add_watch",
            "wallet_balances", "wallet_change_seed", "wallet_contains", "wallet_create",
            "wallet_destroy", "wallet_export", "wallet_frontiers", "wallet_history", "wallet_info",
            "wallet_ledger", "wallet_lock", "wallet_locked", "wallet_receivable",
            "wallet_pending", "wallet_representative", "wallet_representative_set",
            "wallet_republish", "wallet_work_get", "work_cancel", "work_generate", "work_get",
            "work_peer_add", "work_peers", "work_peers_clear", "work_set", "work_validate",
        ];

        for action in expected_actions {
            assert!(
                mapping.contains_key(action),
                "RPC action `{action}` missing from docs/openapi.json discriminator mapping"
            );
        }
    }
}
