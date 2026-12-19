// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Vm} from "forge-std/Vm.sol";
import {TreasuryPolicy} from "../src/TreasuryPolicy.sol";
import {TreasuryDeploy} from "../src/TreasuryDeploy.sol";
import {SepoliaAddresses as S} from "./SepoliaAddresses.sol";
import {MainnetAddresses as M} from "./MainnetAddresses.sol";

/// The treasury scripts on either chain: Sepolia (testnet-app.json, owners' keys sign in the script) or
/// Ethereum mainnet (mainnet.json, owners are hardware wallets: the scripts write a Safe Transaction Builder
/// batch instead of sending).
library Net {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function mainnet() internal view returns (bool) {
        require(block.chainid == 1 || block.chainid == 11155111, "Ethereum mainnet or Sepolia only");
        return block.chainid == 1;
    }

    function deployment() internal view returns (string memory) {
        return vm.readFile(mainnet() ? M.DEPLOYMENT : "../deployments/testnet-app.json");
    }

    function infra() internal view returns (TreasuryDeploy.Infra memory) {
        return mainnet() ? M.infra() : S.infra();
    }

    function policy(bytes32 roleKey, address bot) internal view returns (TreasuryPolicy.Policy memory) {
        return mainnet() ? M.policy(roleKey, bot) : S.policy(roleKey, bot);
    }

    /// Writes `calls` (all to `to`, no value) as a Safe Transaction Builder batch for the owners to import,
    /// review and sign on their hardware wallets.
    function writeBatch(string memory name, address safe, address to, bytes[] memory calls) internal {
        string memory txs = "[";
        for (uint256 i; i < calls.length; i++) {
            txs = string.concat(
                txs,
                i == 0 ? "" : ",",
                '{"to":"',
                vm.toString(to),
                '","value":"0","data":"',
                vm.toString(calls[i]),
                '"}'
            );
        }
        string memory out = string.concat(
            '{"version":"1.0","chainId":"',
            vm.toString(block.chainid),
            '","meta":{"name":"',
            name,
            '","createdFromSafeAddress":"',
            vm.toString(safe),
            '"},"transactions":',
            txs,
            "]}"
        );
        string memory path = string.concat("safe-tx/", name, ".json");
        vm.writeFile(path, out);
    }
}
