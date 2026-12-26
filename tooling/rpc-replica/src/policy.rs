use std::collections::HashSet;

use ethrex_rpc::RpcNamespace;

/// Sorted allowlist of strictly read-only JSON-RPC methods served by `ethrex-rpc-replica`.
///
/// Any method NOT present in this table — including transaction submission (`eth_sendRawTransaction`,
/// `eth_sendTransaction`), stateful filter/subscription mutations (`eth_newFilter`,
/// `eth_uninstallFilter`, `eth_subscribe`, etc.), consensus/engine endpoints (`engine_*`), node
/// administration (`admin_*`), mempool inspection (`txpool_*`), debug/testing endpoints
/// (`debug_*`, `testing_*`), and unknown methods — is rejected fail-closed with JSON-RPC `-32601`
/// before dispatch.
pub const READ_ONLY_REPLICA_METHODS: &[&str] = &[
    "eth_blobBaseFee",
    "eth_blockNumber",
    "eth_call",
    "eth_callBundle",
    "eth_capabilities",
    "eth_chainId",
    "eth_config",
    "eth_createAccessList",
    "eth_estimateGas",
    "eth_feeHistory",
    "eth_gasPrice",
    "eth_getBalance",
    "eth_getBlockByHash",
    "eth_getBlockByNumber",
    "eth_getBlockReceipts",
    "eth_getBlockTransactionCountByHash",
    "eth_getBlockTransactionCountByNumber",
    "eth_getCode",
    "eth_getHeaderByHash",
    "eth_getHeaderByNumber",
    "eth_getLogs",
    "eth_getProof",
    "eth_getRawTransactionByBlockHashAndIndex",
    "eth_getRawTransactionByBlockNumberAndIndex",
    "eth_getRawTransactionByHash",
    "eth_getStorageAt",
    "eth_getStorageValues",
    "eth_getTransactionByBlockHashAndIndex",
    "eth_getTransactionByBlockNumberAndIndex",
    "eth_getTransactionByHash",
    "eth_getTransactionCount",
    "eth_getTransactionReceipt",
    "eth_getUncleCountByBlockHash",
    "eth_getUncleCountByBlockNumber",
    "eth_maxPriorityFeePerGas",
    "eth_simulateV1",
    "eth_syncing",
    "net_listening",
    "net_peerCount",
    "net_version",
    "web3_clientVersion",
    "web3_sha3",
];

/// Returns `true` iff `method` is explicitly allowed on a read-only RPC replica.
#[inline]
pub fn is_allowed_read_only_method(method: &str) -> bool {
    READ_ONLY_REPLICA_METHODS.binary_search(&method).is_ok()
}

/// Public namespaces enabled on the replica's `RpcApiContext`.
pub fn replica_allowed_namespaces() -> HashSet<RpcNamespace> {
    HashSet::from([RpcNamespace::Eth, RpcNamespace::Net, RpcNamespace::Web3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_is_strictly_sorted_and_deduplicated() {
        for pair in READ_ONLY_REPLICA_METHODS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "READ_ONLY_REPLICA_METHODS must be strictly sorted & unique: {:?} vs {:?}",
                pair[0],
                pair[1]
            );
        }
        for method in READ_ONLY_REPLICA_METHODS {
            assert!(
                is_allowed_read_only_method(method),
                "binary_search must find every listed method: {method}"
            );
        }
    }

    #[test]
    fn mutating_admin_engine_filter_and_unknown_methods_are_rejected_fail_closed() {
        let forbidden = [
            "eth_sendRawTransaction",
            "eth_sendTransaction",
            "eth_newFilter",
            "eth_newBlockFilter",
            "eth_newPendingTransactionFilter",
            "eth_uninstallFilter",
            "eth_getFilterChanges",
            "eth_getFilterLogs",
            "eth_subscribe",
            "eth_unsubscribe",
            "engine_newPayloadV3",
            "engine_newPayloadV4",
            "engine_newPayloadV5",
            "engine_forkchoiceUpdatedV3",
            "engine_getPayloadV4",
            "engine_exchangeCapabilities",
            "admin_nodeInfo",
            "admin_peers",
            "admin_setLogLevel",
            "debug_setHead",
            "debug_traceBlockByNumber",
            "debug_getRawBlock",
            "eth_getBlockAccessList",
            "txpool_status",
            "txpool_content",
            "testing_buildBlockV1",
            "personal_sendTransaction",
            "eth_nonexistentMethod",
            "",
        ];
        for method in forbidden {
            assert!(
                !is_allowed_read_only_method(method),
                "method {method:?} must be rejected on a read-only RPC replica"
            );
        }
    }

    #[test]
    fn every_allowed_method_belongs_to_replica_namespaces() {
        let namespaces = replica_allowed_namespaces();
        for method in READ_ONLY_REPLICA_METHODS {
            let prefix = method.split('_').next().unwrap_or_default();
            let ns = RpcNamespace::from_prefix(prefix)
                .unwrap_or_else(|| panic!("unknown namespace prefix in {method}"));
            assert!(
                namespaces.contains(&ns),
                "allowed method {method} belongs to disabled namespace {ns:?}"
            );
        }
    }
}
