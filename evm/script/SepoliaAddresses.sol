// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {TreasuryPolicy} from "../src/TreasuryPolicy.sol";
import {TreasuryDeploy} from "../src/TreasuryDeploy.sol";

/// Sepolia: the partner's dedicated testnet set, Agama's USDC/AUSD Uniswap V3 pool, CCTP V2, and the Safe/Zodiac
/// infrastructure. Mirrors `deployments/testnet-app.json`; the deployment script checks the two agree.
library SepoliaAddresses {
    // Circle USDC and CCTP V2
    address internal constant USDC = 0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238;
    address internal constant TOKEN_MESSENGER = 0x8FE6B999Dc680CcFDD5Bf7EB0974218be2542DAA;
    uint32 internal constant STELLAR_DOMAIN = 27;
    /// The Agama private-credit adapter on Stellar testnet, as a 32-byte contract id.
    bytes32 internal constant ADAPTER = 0x9b2a34161fea6de543ee2b8d2f183b7b06e74e8312cd1fdd6fe7f97d8064a1f2;

    // the partner's dedicated set
    address internal constant AUSD = 0xB3679dfE5e7F096A9822d2a460E8Fc3D14e4080E;
    address internal constant MASTER_VAULT = 0x4a46Fb6B731cACc4bBBc383fD5c052254B1b8E60;
    address internal constant ENGINE = 0xe669F9FC5BAa8ba9B29fabf904109C6B9EF18fbd;
    address internal constant ORACLE = 0x7FE3116e0e76C16133FF0851B921F29859618BF8;
    address internal constant KYC = 0x5749E04275DD9328B8D8B176185eC59Cbd2D8084;
    /// Agama's testnet account, holding the partner-side roles on the dedicated set (KYC, matching, NAV): it
    /// plays the partner. It is not the treasury and not the cycle bot.
    address internal constant PARTNER_OPERATOR = 0x4Ae5478e01cb01eb26C14c7011F283A13e6631Be;

    // Uniswap V3 (SwapRouter02) and Agama's USDC/AUSD pool, fee 100
    address internal constant SWAP_ROUTER = 0x3bFA4769FB09eefC5a80d6E87c3B9C650f7Ae48E;
    uint24 internal constant SWAP_FEE = 100;

    // Safe v1.4.1 and Zodiac (same addresses on Ethereum mainnet)
    address internal constant SAFE_L2_SINGLETON = 0x29fcB43b46531BcA003ddC8FCB67FFE91900C762;
    address internal constant SAFE_PROXY_FACTORY = 0x4e1DCf7AD4e460CfD30791CCC4F9c8a4f820ec67;
    address internal constant SAFE_FALLBACK_HANDLER = 0xfd0732Dc9E303f09fCEf3a7388Ad10A83459Ec99;
    address internal constant MODULE_PROXY_FACTORY = 0x000000000000aDdB49795b0f9bA5BC298cDda236;
    address internal constant ROLES_MASTERCOPY = 0xF2964CE6161ce0e75964Fe7927cE114cb0B283D5;

    function infra() internal pure returns (TreasuryDeploy.Infra memory) {
        return TreasuryDeploy.Infra({
            safeSingleton: SAFE_L2_SINGLETON,
            safeProxyFactory: SAFE_PROXY_FACTORY,
            safeFallbackHandler: SAFE_FALLBACK_HANDLER,
            moduleProxyFactory: MODULE_PROXY_FACTORY,
            rolesMastercopy: ROLES_MASTERCOPY
        });
    }

    /// Testnet policy: 10 bps max loss per swap (what the cycle asks for: a stolen bot key sandwiching its own
    /// swaps takes at most that), CCTP fee up to 3 bps (fast is ~1), 500,000 a day of swaps, burns and orders,
    /// no approval above 500,000.
    function policy(bytes32 roleKey, address bot) internal pure returns (TreasuryPolicy.Policy memory p) {
        p.roleKey = roleKey;
        p.bot = bot;
        p.usdc = USDC;
        p.ausd = AUSD;
        p.fundShares = MASTER_VAULT;
        p.swapRouter = SWAP_ROUTER;
        p.swapFee = SWAP_FEE;
        p.matchingEngine = ENGINE;
        p.tokenMessenger = TOKEN_MESSENGER;
        p.stellarDomain = STELLAR_DOMAIN;
        p.adapter = ADAPTER;
        p.swapMaxLossBps = 10;
        p.burnMaxFeeBps = 3;
        p.swapPerDay = 500_000e6;
        p.burnPerDay = 500_000e6;
        p.orderPerDay = 500_000e6;
        p.approveMax = 500_000e6;
    }
}
