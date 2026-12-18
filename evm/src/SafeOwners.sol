// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Vm} from "forge-std/Vm.sol";
import {ISafe, Operation} from "./interfaces/IRoles.sol";

/// A Safe transaction signed by owner keys (scripts and tests): the Safe's own hash, one ECDSA signature per key,
/// concatenated in ascending signer order as the Safe requires.
library SafeOwners {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function signatures(ISafe safe, address to, bytes memory data, uint256[] memory keys)
        internal
        view
        returns (bytes memory sigs)
    {
        bytes32 h = txHash(safe, to, data);
        address[] memory signers = new address[](keys.length);
        for (uint256 i; i < keys.length; i++) {
            signers[i] = vm.addr(keys[i]);
        }
        // ascending signer address
        for (uint256 i; i < keys.length; i++) {
            for (uint256 j = i + 1; j < keys.length; j++) {
                if (signers[j] < signers[i]) {
                    (signers[i], signers[j]) = (signers[j], signers[i]);
                    (keys[i], keys[j]) = (keys[j], keys[i]);
                }
            }
        }
        for (uint256 i; i < keys.length; i++) {
            (uint8 v, bytes32 r, bytes32 s) = vm.sign(keys[i], h);
            sigs = abi.encodePacked(sigs, r, s, v);
        }
    }

    function txHash(ISafe safe, address to, bytes memory data) internal view returns (bytes32) {
        uint256 n = safe.nonce();
        return safe.getTransactionHash(to, 0, data, Operation.Call, 0, 0, 0, address(0), address(0), n);
    }

    function exec(ISafe safe, address to, bytes memory data, bytes memory sigs) internal returns (bool) {
        return safe.execTransaction(to, 0, data, Operation.Call, 0, 0, 0, address(0), payable(address(0)), sigs);
    }
}
