// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Script, console} from "forge-std/Script.sol";

interface ISafeOwners {
    function getOwners() external view returns (address[] memory);
    function getThreshold() external view returns (uint256);
    function nonce() external view returns (uint256);
    function swapOwner(address prev, address old, address next) external;
    function getTransactionHash(
        address to,
        uint256 value,
        bytes calldata data,
        uint8 operation,
        uint256 safeTxGas,
        uint256 baseGas,
        uint256 gasPrice,
        address gasToken,
        address refundReceiver,
        uint256 nonce
    ) external view returns (bytes32);
    function execTransaction(
        address to,
        uint256 value,
        bytes calldata data,
        uint8 operation,
        uint256 safeTxGas,
        uint256 baseGas,
        uint256 gasPrice,
        address gasToken,
        address payable refundReceiver,
        bytes calldata signatures
    ) external payable returns (bool);
}

interface IMultiSend {
    function multiSend(bytes calldata transactions) external payable;
}

/// Replaces the Safe's three owners in one transaction, signed by two of the old ones. The threshold does not change.
///   SAFE=0x… NEW_OWNERS=0x…,0x…,0x… OWNER1_KEY=… OWNER2_KEY=… DEPLOYER_KEY=… forge script script/ReplaceOwners.s.sol --rpc-url …
contract ReplaceOwners is Script {
    IMultiSend constant MULTI_SEND_CALL_ONLY = IMultiSend(0x9641d764fc13c8B624c04430C7356C1C7C8102e2); // Safe 1.4.1

    function run() external {
        ISafeOwners safe = ISafeOwners(vm.envAddress("SAFE"));
        address[] memory next = vm.envAddress("NEW_OWNERS", ",");
        _send(safe, _batch(safe, next));

        address[] memory got = safe.getOwners();
        require(got.length == 3 && safe.getThreshold() == 2, "not 2 of 3");
        for (uint256 i; i < 3; i++) {
            require(got[i] == next[i], "owner");
            console.log("owner", got[i]);
        }
    }

    function _batch(ISafeOwners safe, address[] memory next) internal view returns (bytes memory) {
        address[] memory old = safe.getOwners();
        require(old.length == 3 && next.length == 3 && safe.getThreshold() == 2, "expected 2 of 3");
        bytes memory batch;
        address prev = address(1); // the owners' linked list starts at its sentinel
        for (uint256 i; i < 3; i++) {
            bytes memory call = abi.encodeCall(ISafeOwners.swapOwner, (prev, old[i], next[i]));
            batch = abi.encodePacked(batch, uint8(0), address(safe), uint256(0), call.length, call);
            prev = next[i];
        }
        return abi.encodeCall(IMultiSend.multiSend, (batch));
    }

    function _send(ISafeOwners safe, bytes memory data) internal {
        address to = address(MULTI_SEND_CALL_ONLY);
        address payable none = payable(address(0));
        bytes32 h = safe.getTransactionHash(to, 0, data, 1, 0, 0, 0, none, none, safe.nonce());
        bytes memory sigs = _sign(h, vm.envUint("OWNER1_KEY"), vm.envUint("OWNER2_KEY"));
        vm.broadcast(vm.envUint("DEPLOYER_KEY")); // only pays the gas
        safe.execTransaction(to, 0, data, 1, 0, 0, 0, none, none, sigs);
    }

    /// Safe wants the signatures in the order of the signers' addresses.
    function _sign(bytes32 h, uint256 a, uint256 b) internal pure returns (bytes memory) {
        if (vm.addr(a) > vm.addr(b)) (a, b) = (b, a);
        (uint8 v1, bytes32 r1, bytes32 s1) = vm.sign(a, h);
        (uint8 v2, bytes32 r2, bytes32 s2) = vm.sign(b, h);
        return abi.encodePacked(r1, s1, v1, r2, s2, v2);
    }
}
