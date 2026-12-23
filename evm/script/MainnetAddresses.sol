// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Vm} from "forge-std/Vm.sol";
import {TreasuryPolicy} from "../src/TreasuryPolicy.sol";
import {TreasuryDeploy} from "../src/TreasuryDeploy.sol";

/// Ethereum mainnet. Circle, Agora, Uniswap, Safe and Zodiac addresses are fixed here (each checked on-chain,
/// 2026-12-19); the partner's contracts and the Stellar adapter come from `deployments/mainnet.json`, filled in
/// when the partner gives its production set (docs/MAINNET.md).
library MainnetAddresses {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    string internal constant DEPLOYMENT = "../deployments/mainnet.json";

    // Circle USDC and CCTP V2 (TokenMessengerV2; its localMessageTransmitter is 0x81D40F21…4B64)
    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant TOKEN_MESSENGER = 0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d;
    uint32 internal constant STELLAR_DOMAIN = 27;
    // Agora AUSD, the fund's payment token, and the AUSD/USDC Uniswap V3 pool the partner named (fee 100)
    address internal constant AUSD = 0x00000000eFE302BEAA2b3e6e1b18d08D69a9012a;
    address internal constant SWAP_ROUTER = 0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45; // SwapRouter02
    uint24 internal constant SWAP_FEE = 100;

    // Safe v1.4.1 (the L1 singleton on mainnet) and Zodiac
    address internal constant SAFE_SINGLETON = 0x41675C099F32341bf84BFc5382aF534df5C7461a;
    address internal constant SAFE_PROXY_FACTORY = 0x4e1DCf7AD4e460CfD30791CCC4F9c8a4f820ec67;
    address internal constant SAFE_FALLBACK_HANDLER = 0xfd0732Dc9E303f09fCEf3a7388Ad10A83459Ec99;
    address internal constant MODULE_PROXY_FACTORY = 0x000000000000aDdB49795b0f9bA5BC298cDda236;
    address internal constant ROLES_MASTERCOPY = 0xF2964CE6161ce0e75964Fe7927cE114cb0B283D5;

    function infra() internal pure returns (TreasuryDeploy.Infra memory) {
        return TreasuryDeploy.Infra({
            safeSingleton: SAFE_SINGLETON,
            safeProxyFactory: SAFE_PROXY_FACTORY,
            safeFallbackHandler: SAFE_FALLBACK_HANDLER,
            moduleProxyFactory: MODULE_PROXY_FACTORY,
            rolesMastercopy: ROLES_MASTERCOPY
        });
    }

    /// Launch policy: same loss bounds as testnet (10 bps a swap, CCTP fee up to 3 bps), 500,000 a day of
    /// swaps, burns and orders, no approval above 500,000. Raised by the owners as the vault grows.
    function policy(bytes32 roleKey, address bot) internal view returns (TreasuryPolicy.Policy memory p) {
        string memory j = vm.readFile(DEPLOYMENT);
        require(vm.parseJsonUint(j, ".partner.evmChainId") == 1, "deployments/mainnet.json: evmChainId");
        require(vm.parseJsonAddress(j, ".partner.asset") == AUSD, "partner.asset is not AUSD");
        require(vm.parseJsonAddress(j, ".partner.swap.router") == SWAP_ROUTER, "partner.swap.router");
        require(vm.parseJsonUint(j, ".partner.swap.fee") == SWAP_FEE, "partner.swap.fee");
        p.roleKey = roleKey;
        p.bot = bot;
        p.usdc = USDC;
        p.ausd = AUSD;
        // the partner is not in production yet: the treasury is deployed with a bot that is allowed nothing, and the
        // owners apply the policy (UpdatePolicy) once its addresses are known
        bool pending = !vm.keyExistsJson(j, ".partner.masterVault");
        if (!pending) {
            p.fundShares = vm.parseJsonAddress(j, ".partner.masterVault");
            p.matchingEngine = vm.parseJsonAddress(j, ".partner.matchingEngine");
        }
        p.swapRouter = SWAP_ROUTER;
        p.swapFee = SWAP_FEE;
        p.tokenMessenger = TOKEN_MESSENGER;
        p.stellarDomain = STELLAR_DOMAIN;
        // the treasury is deployed before the Stellar adapter exists (the adapter names the Safe as its CCTP
        // recipient): burns stay closed (adapter 0) until the owners run SetBurnTarget
        p.adapter =
            vm.keyExistsJson(j, ".treasury.adapter32") ? vm.parseJsonBytes32(j, ".treasury.adapter32") : bytes32(0);
        require(pending || p.fundShares.code.length > 0, "partner fund not deployed");
        require(pending || p.matchingEngine.code.length > 0, "partner contracts not deployed");
        p.swapMaxLossBps = 10;
        p.burnMaxFeeBps = 3;
        p.swapPerDay = 500_000e6;
        p.burnPerDay = 500_000e6;
        p.orderPerDay = 500_000e6;
        p.approveMax = 500_000e6;
    }
}
