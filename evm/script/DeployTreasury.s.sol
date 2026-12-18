// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Script, console} from "forge-std/Script.sol";
import {TreasuryPolicy} from "../src/TreasuryPolicy.sol";
import {TreasuryDeploy} from "../src/TreasuryDeploy.sol";
import {SepoliaAddresses as A} from "./SepoliaAddresses.sol";

/// Deploys the Agama treasury (Safe + Zodiac Roles + custom conditions) on Sepolia and checks it.
///
///   OWNERS=0xa,0xb,0xc THRESHOLD=2 BOT=0xbot forge script script/DeployTreasury.s.sol \
///     --rpc-url $SEPOLIA_RPC_URL --private-key $DEPLOYER_KEY --broadcast
///
/// The deployer only pays gas and owns Roles for the duration of the script; at the end the Safe owns it.
/// Cross-checks the partner and CCTP addresses against deployments/testnet-app.json first.
contract DeployTreasury is Script {
    bytes32 constant ROLE = "agama-cycle";

    function run() external {
        require(block.chainid == 11155111, "Sepolia only");
        address[] memory owners = vm.envAddress("OWNERS", ",");
        uint256 threshold = vm.envUint("THRESHOLD");
        address bot = vm.envAddress("BOT");
        uint256 salt = vm.envOr("SALT", uint256(keccak256("agama-treasury-sepolia")));
        require(threshold >= 2 && threshold <= owners.length, "threshold");
        for (uint256 i; i < owners.length; i++) {
            require(owners[i] != bot, "the bot cannot be an owner");
        }

        string memory j = vm.readFile("../deployments/testnet-app.json");
        require(vm.parseJsonAddress(j, ".partner.masterVault") == A.MASTER_VAULT, "masterVault");
        require(vm.parseJsonAddress(j, ".partner.matchingEngine") == A.ENGINE, "matchingEngine");
        require(vm.parseJsonAddress(j, ".partner.asset") == A.AUSD, "asset");
        require(vm.parseJsonAddress(j, ".partner.swap.router") == A.SWAP_ROUTER, "router");
        require(vm.parseJsonUint(j, ".partner.swap.fee") == A.SWAP_FEE, "fee");

        TreasuryPolicy.Policy memory p = A.policy(ROLE, bot);
        vm.startBroadcast();
        (, address deployer,) = vm.readCallers();
        TreasuryDeploy.Deployed memory d = TreasuryDeploy.deploy(A.infra(), owners, threshold, p, salt, deployer);
        vm.stopBroadcast();
        TreasuryDeploy.check(d, owners, threshold, bot);

        console.log("safe", d.safe);
        console.log("roles", d.roles);
        console.log("swapCondition", d.swapCondition);
        console.log("burnCondition", d.burnCondition);
        console.log("moduleSetup", d.moduleSetup);
        console.logBytes32(ROLE);
    }
}
