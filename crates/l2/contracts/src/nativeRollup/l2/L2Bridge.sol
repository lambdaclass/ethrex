// SPDX-License-Identifier: MIT
pragma solidity ^0.8.27;

import {MerkleProof} from "@openzeppelin/contracts/utils/cryptography/MerkleProof.sol";

/// @title L2Bridge — Unified L1 message processing and withdrawal bridge for Native Rollups PoC.
///
/// Deployed at 0x000000000000000000000000000000000000fffd (L2 predeploy).
/// Preminted with a large ETH balance in L2 genesis to cover all future L1
/// messages.
///
/// L1 Messages: the relayer calls processL1Message() for each pending L1
/// message, providing a Merkle proof against the L1 messages root. The root
/// is anchored via parent_beacon_block_root and stored by the EIP-4788
/// BEACON_ROOTS system contract. The state root check at the end of EXECUTE
/// implicitly guarantees correct message processing.
///
/// Withdrawals: users call withdraw() to lock ETH, write the withdrawal hash
/// to `sentMessages` storage, and emit WithdrawalInitiated. The L1 contract
/// verifies withdrawals via MPT storage proofs against the L2 state root.
///
/// Storage layout (NativeRollup.sol reads `sentMessages` at slot 3 for
/// withdrawal proofs — do NOT reorder slots 0-3):
///   Slot 0: relayer (address)
///   Slot 1: l1MessageNonce (uint256)
///   Slot 2: withdrawalNonce (uint256)
///   Slot 3: sentMessages (mapping(bytes32 => bool))
///   Slot 4: recoverableBalance (mapping(address => uint256))
contract L2Bridge {
    address public relayer;
    uint256 public l1MessageNonce;
    uint256 public withdrawalNonce;
    mapping(bytes32 => bool) public sentMessages;
    /// I6: ETH from L1 messages whose L2 subcall failed or was not made. Credited to the
    /// beneficiary that the sender of the message chose (`refundTo`), so it is recoverable
    /// via `claimRecoverable` instead of being stranded in the bridge with the nonce already
    /// consumed. The recipient (`to`) may be a contract that cannot call it.
    mapping(address => uint256) public recoverableBalance;

    /// @dev EIP-4788 BEACON_ROOTS system contract address.
    /// parent_beacon_block_root is stored here during block processing.
    /// For native rollups, this carries the L1 messages Merkle root.
    address constant BEACON_ROOTS_ADDRESS = 0x000F3df6D732807Ef1319fB7B8bB8522d0Beac02;

    event L1MessageProcessed(
        address indexed from,
        address indexed to,
        uint256 value,
        uint256 gasLimit,
        bytes32 dataHash,
        uint256 indexed nonce,
        bytes32 messageHash
    );

    event WithdrawalInitiated(
        address indexed from,
        address indexed receiver,
        uint256 amount,
        uint256 indexed messageId
    );

    /// Emitted when an L1 message's L2 subcall fails or is not made and its `value` is parked
    /// in `recoverableBalance[refundTo]` for later `claimRecoverable`.
    event L1MessageRecoverable(address indexed refundTo, uint256 value, uint256 indexed nonce);

    event RelayerChanged(address indexed oldRelayer, address indexed newRelayer);

    /// @notice Process a single L1 message: verify Merkle proof, execute subcall, emit event.
    /// @dev If the subcall fails, the nonce is still incremented (so L1/L2 nonces
    ///      stay in sync) but the message's `value` is credited to
    ///      `recoverableBalance[refundTo]` (I6) so the beneficiary can reclaim
    ///      it via `claimRecoverable` instead of losing it in the bridge.
    /// @param from        Original L1 sender (msg.sender on L1).
    /// @param to          Target address on L2.
    /// @param refundTo    Who can reclaim `value` on L2 if the subcall fails.
    /// @param value       Amount of ETH to send.
    /// @param gasLimit    Maximum gas for the L2 subcall.
    /// @param data        Calldata to execute on L2 (can be empty for simple ETH transfers).
    /// @param nonce       Nonce from the L1 message (must match current l1MessageNonce).
    /// @param merkleProof Merkle proof against the L1 messages root, which is
    ///        anchored via `parent_beacon_block_root` in the EIP-4788
    ///        BEACON_ROOTS contract (see `_getBeaconRoot` below).
    function processL1Message(
        address from,
        address to,
        address refundTo,
        uint256 value,
        uint256 gasLimit,
        bytes calldata data,
        uint256 nonce,
        bytes32[] calldata merkleProof
    ) external {
        bytes32 dataHash = keccak256(data);
        bytes32 messageHash =
            _takeL1Message(from, to, refundTo, value, gasLimit, dataHash, nonce, merkleProof);

        // Execute the L2 subcall. Don't revert on failure — the nonce must stay
        // in sync with L1. On failure, park `value` in the recoverable ledger
        // (I6) so it is not stranded.
        // Its return data is not copied, as `to.call(data)` would: the recipient chooses how
        // much there is, and the copy costs the bridge's own gas. A recipient could make
        // every relayer tx of its message run out of gas, and no later message could be
        // processed.
        bytes memory callData = data;
        bool ok;
        // solhint-disable-next-line no-inline-assembly
        assembly ("memory-safe") {
            ok := call(gasLimit, to, value, add(callData, 0x20), mload(callData), 0, 0)
        }
        if (!ok) {
            _keepForRefund(refundTo, value, nonce);
        }

        emit L1MessageProcessed(from, to, value, gasLimit, dataHash, nonce, messageHash);
    }

    /// @notice Process a single L1 message as one whose subcall fails, without making it:
    /// `refundTo` can reclaim its `value` via `claimRecoverable`.
    /// @dev For a message whose subcall no block can make if `NativeRollup.advance()` has to
    ///      settle it: it makes an EIP-7685 execution request, which the EXECUTE precompile
    ///      rejects, or reads more state than fits in the precompile's input. Messages are
    ///      processed in order, so without this it would hold up every later one for good.
    ///      Takes the hash of the message's data, so the size of the data does not matter.
    ///      The other parameters are those of `processL1Message`.
    /// @param dataHash    keccak256 of the message's calldata.
    function processL1MessageWithoutCall(
        address from,
        address to,
        address refundTo,
        uint256 value,
        uint256 gasLimit,
        bytes32 dataHash,
        uint256 nonce,
        bytes32[] calldata merkleProof
    ) external {
        bytes32 messageHash =
            _takeL1Message(from, to, refundTo, value, gasLimit, dataHash, nonce, merkleProof);
        _keepForRefund(refundTo, value, nonce);
        emit L1MessageProcessed(from, to, value, gasLimit, dataHash, nonce, messageHash);
    }

    /// @dev Take the next L1 message: check that the relayer sends it, that it is the one after
    ///      the last processed, and its Merkle proof. Returns the hash of the message.
    function _takeL1Message(
        address from,
        address to,
        address refundTo,
        uint256 value,
        uint256 gasLimit,
        bytes32 dataHash,
        uint256 nonce,
        bytes32[] calldata merkleProof
    ) internal returns (bytes32 messageHash) {
        require(msg.sender == relayer, "L2Bridge: not relayer");
        require(nonce == l1MessageNonce, "L2Bridge: nonce mismatch");
        l1MessageNonce = nonce + 1;

        // Compute message hash (same 188-byte preimage as L1's _recordL1Message)
        messageHash =
            keccak256(abi.encodePacked(from, to, refundTo, value, gasLimit, dataHash, nonce));

        // Verify Merkle proof against the L1 messages root.
        // The root is stored by the EIP-4788 system contract via parent_beacon_block_root.
        // Query it with block.timestamp (set during this block's processing).
        bytes32 root = _getBeaconRoot(block.timestamp);
        require(root != bytes32(0), "L2Bridge: no L1 anchor");
        require(MerkleProof.verify(merkleProof, root, messageHash), "L2Bridge: invalid proof");
    }

    /// @dev Keep the `value` of a message whose subcall failed or was not made for `refundTo` (I6).
    function _keepForRefund(address refundTo, uint256 value, uint256 nonce) internal {
        if (value > 0) {
            recoverableBalance[refundTo] += value;
            emit L1MessageRecoverable(refundTo, value, nonce);
        }
    }

    /// @notice Withdraw ETH parked by a failed L1 message subcall. Callable by
    /// the beneficiary (`refundTo`) of the failed message.
    function claimRecoverable() external {
        uint256 amount = recoverableBalance[msg.sender];
        require(amount > 0, "L2Bridge: nothing to recover");
        recoverableBalance[msg.sender] = 0;
        (bool sent, ) = msg.sender.call{value: amount}("");
        require(sent, "L2Bridge: recover transfer failed");
    }

    /// @notice Rotate the authorized relayer. Callable only by the current
    /// relayer (self-rotation), so a compromised/dev key can be replaced.
    function setRelayer(address newRelayer) external {
        require(msg.sender == relayer, "L2Bridge: not relayer");
        require(newRelayer != address(0), "L2Bridge: relayer is zero");
        emit RelayerChanged(relayer, newRelayer);
        relayer = newRelayer;
    }

    /// @notice Initiate a withdrawal by sending ETH with the L1 receiver address.
    /// @dev The ETH stays locked in the bridge contract (not burned). On L1,
    ///      claimWithdrawal releases the corresponding ETH from NativeRollup.
    /// @param _receiver Address on L1 that will receive the withdrawn ETH.
    function withdraw(address _receiver) external payable {
        require(msg.value > 0, "Withdrawal amount must be positive");
        require(_receiver != address(0), "Invalid receiver");

        uint256 msgId = withdrawalNonce;
        withdrawalNonce = msgId + 1;

        bytes32 withdrawalHash = keccak256(abi.encodePacked(msg.sender, _receiver, msg.value, msgId));
        sentMessages[withdrawalHash] = true;

        emit WithdrawalInitiated(msg.sender, _receiver, msg.value, msgId);
    }

    /// @dev Read the beacon root (L1 messages Merkle root) from the EIP-4788 system contract.
    /// The system contract stores parent_beacon_block_root at a ring buffer keyed by timestamp.
    function _getBeaconRoot(uint256 timestamp) internal view returns (bytes32) {
        (bool success, bytes memory data) = BEACON_ROOTS_ADDRESS.staticcall(abi.encode(timestamp));
        if (!success || data.length < 32) return bytes32(0);
        return abi.decode(data, (bytes32));
    }
}
