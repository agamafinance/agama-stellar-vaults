// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {IRoles, ISafe, ISafeProxyFactory, IModuleProxyFactory} from "./interfaces/IRoles.sol";
import {TreasuryPolicy} from "./TreasuryPolicy.sol";
import {SafeModuleSetup} from "./SafeModuleSetup.sol";
import {StableSwapMinOutCondition} from "./conditions/StableSwapMinOutCondition.sol";
import {CctpMaxFeeCondition} from "./conditions/CctpMaxFeeCondition.sol";

/// Deploys the Agama treasury on Ethereum, in one go and without any owner signature:
///
/// 1. the two custom conditions;
/// 2. a Zodiac Roles v2 proxy, owned for now by `deployer` (the account sending these calls);
/// 3. a Safe v1.4.1 with the owners and threshold given, whose `setup` enables the Roles module;
/// 4. Roles pointed at the Safe (avatar, target), the policy applied, ownership handed to the Safe.
///
/// From then on only the Safe's owners (threshold) can change the policy or remove the module. Callers verify
/// the result with `check` before trusting it.
library TreasuryDeploy {
    struct Infra {
        address safeSingleton; // SafeL2 v1.4.1
        address safeProxyFactory;
        address safeFallbackHandler; // CompatibilityFallbackHandler v1.4.1
        address moduleProxyFactory; // Zodiac
        address rolesMastercopy; // Roles v2.1
    }

    struct Deployed {
        address safe;
        address roles;
        address swapCondition;
        address burnCondition;
        address moduleSetup;
    }

    error NotConfigured(string what);

    function deploy(
        Infra memory infra,
        address[] memory owners,
        uint256 threshold,
        TreasuryPolicy.Policy memory p,
        uint256 salt,
        address deployer
    ) internal returns (Deployed memory d) {
        d.swapCondition = address(new StableSwapMinOutCondition(p.usdc, p.ausd));
        d.burnCondition = address(new CctpMaxFeeCondition());
        d.moduleSetup = address(new SafeModuleSetup());
        p.swapCondition = d.swapCondition;
        p.burnCondition = d.burnCondition;

        // Roles first, avatar/target set to the deployer until the Safe exists.
        d.roles = IModuleProxyFactory(infra.moduleProxyFactory)
            .deployModule(
                infra.rolesMastercopy,
                abi.encodeWithSignature("setUp(bytes)", abi.encode(deployer, deployer, deployer)),
                salt
            );

        bytes memory init = abi.encodeCall(
            ISafe.setup,
            (
                owners,
                threshold,
                d.moduleSetup,
                abi.encodeCall(SafeModuleSetup.enableModule, (d.roles)),
                infra.safeFallbackHandler,
                address(0),
                0,
                payable(address(0))
            )
        );
        d.safe = ISafeProxyFactory(infra.safeProxyFactory).createProxyWithNonce(infra.safeSingleton, init, salt);

        IRoles r = IRoles(d.roles);
        r.setAvatar(d.safe);
        r.setTarget(d.safe);
        // no fund yet: the bot gets its role with no permission in it
        if (p.fundShares == address(0)) TreasuryPolicy.assign(r, p);
        else TreasuryPolicy.apply_(r, p);
        r.transferOwnership(d.safe);
    }

    /// Reverts unless the deployed treasury is wired as intended.
    function check(Deployed memory d, address[] memory owners, uint256 threshold, address bot) internal view {
        ISafe s = ISafe(d.safe);
        IRoles r = IRoles(d.roles);
        if (s.getThreshold() != threshold) revert NotConfigured("threshold");
        address[] memory o = s.getOwners();
        if (o.length != owners.length) revert NotConfigured("owners");
        for (uint256 i; i < owners.length; i++) {
            bool found;
            for (uint256 j; j < o.length; j++) {
                if (o[j] == owners[i]) found = true;
            }
            if (!found) revert NotConfigured("owner missing");
        }
        if (!s.isModuleEnabled(d.roles)) revert NotConfigured("roles not a Safe module");
        // Roles is the Safe's only module: any other could move funds outside the policy
        (address[] memory mods,) = s.getModulesPaginated(address(0x1), 10);
        if (mods.length != 1 || mods[0] != d.roles) revert NotConfigured("modules other than roles");
        if (r.owner() != d.safe) revert NotConfigured("roles owner");
        if (r.avatar() != d.safe || r.target() != d.safe) revert NotConfigured("roles avatar/target");
        if (!r.isModuleEnabled(bot)) revert NotConfigured("bot not enabled on roles");
    }
}
