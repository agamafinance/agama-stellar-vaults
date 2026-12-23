// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Script, console} from "forge-std/Script.sol";
import {IRoles, ISafe} from "../src/interfaces/IRoles.sol";
import {TreasuryPolicy} from "../src/TreasuryPolicy.sol";
import {SafeOwners} from "../src/SafeOwners.sol";
import {Net} from "./Net.sol";

/// Re-applies the whole cycle-bot policy (`TreasuryPolicy.scopeCalls`, from `SepoliaAddresses.policy`) to the
/// deployed Roles: one Safe transaction per Roles call, each signed by two owners. Scopes are replaced, the
/// allowances reset to full.
///
///   OWNER_A_KEY=... OWNER_B_KEY=... forge script script/UpdatePolicy.s.sol --rpc-url sepolia --broadcast \
///     --gas-estimate-multiplier 1000   # Roles stores scopes as code: estimates come out far too low
///
/// On mainnet the owners sign apart: propose the same calls (a MultiSend batch) in the Safe interface.
contract UpdatePolicy is Script {
    function run() external {
        string memory j = Net.deployment();
        ISafe safe = ISafe(vm.parseJsonAddress(j, ".treasury.safe"));
        address roles = vm.parseJsonAddress(j, ".treasury.roles");
        TreasuryPolicy.Policy memory p =
            Net.policy(vm.parseJsonBytes32(j, ".treasury.roleKey"), vm.parseJsonAddress(j, ".treasury.bot"));
        // mainnet before the partner's launch: a policy with no fund would open approvals and swaps for nothing
        require(p.fundShares != address(0) && p.matchingEngine != address(0), "no partner addresses yet");
        p.swapCondition = vm.parseJsonAddress(j, ".treasury.swapCondition");
        p.burnCondition = vm.parseJsonAddress(j, ".treasury.burnCondition");
        require(p.adapter == vm.parseJsonBytes32(j, ".treasury.adapter32"), "ADAPTER is not the deployed adapter");
        require(IRoles(roles).owner() == address(safe), "the Safe does not own Roles");

        bytes[] memory calls = TreasuryPolicy.scopeCalls(p, uint64(block.timestamp));
        if (Net.mainnet()) {
            Net.writeBatch("update-policy", address(safe), roles, calls);
            console.log(
                "mainnet: import safe-tx/update-policy.json in the Safe Transaction Builder; calls:", calls.length
            );
            return;
        }
        uint256[] memory keys = new uint256[](2);
        keys[0] = vm.envUint("OWNER_A_KEY");
        keys[1] = vm.envUint("OWNER_B_KEY");
        vm.startBroadcast(keys[0]);
        for (uint256 i; i < calls.length; i++) {
            bytes memory sigs = SafeOwners.signatures(safe, roles, calls[i], keys);
            require(SafeOwners.exec(safe, roles, calls[i], sigs), "Safe transaction failed");
        }
        vm.stopBroadcast();
        console.log("policy applied, Roles calls:", calls.length);
    }
}
