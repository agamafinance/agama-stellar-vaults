// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Script, console} from "forge-std/Script.sol";
import {IRoles, ISafe} from "../src/interfaces/IRoles.sol";
import {TreasuryPolicy} from "../src/TreasuryPolicy.sol";
import {SafeOwners} from "../src/SafeOwners.sol";
import {SepoliaAddresses as A} from "./SepoliaAddresses.sol";

/// Points the cycle bot's CCTP burns at the current Stellar adapter (`SepoliaAddresses.ADAPTER`) after the
/// Stellar contracts are redeployed. The Safe makes the Roles call; two owners sign it.
///
///   OWNER_A_KEY=... OWNER_B_KEY=... forge script script/SetBurnTarget.s.sol --rpc-url sepolia --broadcast
///
/// On mainnet the owners are hardware wallets: propose the same call (`TreasuryPolicy.burnScopeCall`) in the
/// Safe interface instead.
contract SetBurnTarget is Script {
    function run() external {
        require(block.chainid == 11155111, "Sepolia only");
        string memory j = vm.readFile("../deployments/testnet-app.json");
        ISafe safe = ISafe(vm.parseJsonAddress(j, ".treasury.safe"));
        address roles = vm.parseJsonAddress(j, ".treasury.roles");
        TreasuryPolicy.Policy memory p =
            A.policy(vm.parseJsonBytes32(j, ".treasury.roleKey"), vm.parseJsonAddress(j, ".treasury.bot"));
        p.burnCondition = vm.parseJsonAddress(j, ".treasury.burnCondition");
        // the constant must be the adapter the deployment file names: a stale one would point burns elsewhere
        require(p.adapter == vm.parseJsonBytes32(j, ".treasury.adapter32"), "ADAPTER is not the deployed adapter");
        require(IRoles(roles).owner() == address(safe), "the Safe does not own Roles");

        uint256[] memory keys = new uint256[](2);
        keys[0] = vm.envUint("OWNER_A_KEY");
        keys[1] = vm.envUint("OWNER_B_KEY");
        bytes memory data = TreasuryPolicy.burnScopeCall(p);
        bytes memory sigs = SafeOwners.signatures(safe, roles, data, keys);
        vm.startBroadcast(keys[0]);
        require(SafeOwners.exec(safe, roles, data, sigs), "Safe transaction failed");
        vm.stopBroadcast();
        console.log("CCTP burns now go to the adapter");
        console.logBytes32(p.adapter);
    }
}
