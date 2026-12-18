// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {IRoles, ConditionFlat, ParameterType, Operator, ExecutionOptions} from "./interfaces/IRoles.sol";

/// What the cycle bot may do with the Agama treasury Safe on Ethereum, as Zodiac Roles v2 scopes. This is the
/// single source of truth: the deployment script applies it and the fork tests check it.
///
/// The Safe holds the USDC that arrives from Stellar through CCTP, the AUSD it is swapped into, and the fund's
/// shares. The bot holds nothing and can only:
///
/// | target               | function           | conditions                                                          |
/// |----------------------|--------------------|---------------------------------------------------------------------|
/// | USDC                 | approve            | spender = swap router or CCTP TokenMessenger, amount <= approveMax   |
/// | AUSD                 | approve            | spender = swap router or the fund's matching engine, same cap        |
/// | fund shares          | approve            | spender = the matching engine, same cap                              |
/// | swap router          | exactInputSingle   | USDC <-> AUSD only, fee tier fixed, recipient = Safe, amountIn within |
/// |                      |                    | the daily swap allowance, minimum out >= 1:1 - maxLoss (custom)      |
/// | matching engine      | postOrder          | instrument = the fund, tranche 0, price = NAV (10000 bps), payer =   |
/// |                      |                    | receiver = Safe, no ERC-3009 funding, amount within the daily order  |
/// |                      |                    | allowance                                                            |
/// | matching engine      | cancelOrder        | same order constraints                                               |
/// | CCTP TokenMessenger  | depositForBurn     | domain = Stellar, mintRecipient = destinationCaller = the Agama      |
/// |                      |                    | adapter, token = USDC, amount within the daily burn allowance,       |
/// |                      |                    | maxFee <= maxFeeBps of amount (custom)                               |
///
/// Everything else (transfers, approvals to anyone else, other functions, delegatecalls, ETH) is refused. Only
/// the Roles owner, the Safe itself (its owners' multisig), can change this.
library TreasuryPolicy {
    struct Policy {
        bytes32 roleKey;
        address bot;
        address usdc;
        address ausd;
        address fundShares; // the fund's share token (the Master Vault)
        address swapRouter; // Uniswap SwapRouter02
        uint24 swapFee;
        address matchingEngine;
        address tokenMessenger; // CCTP TokenMessengerV2
        uint32 stellarDomain;
        bytes32 adapter; // the Agama adapter's 32-byte Stellar contract id
        address swapCondition; // StableSwapMinOutCondition(usdc, ausd)
        uint16 swapMaxLossBps;
        address burnCondition; // CctpMaxFeeCondition
        uint16 burnMaxFeeBps;
        uint128 swapPerDay; // in token units (USDC and AUSD share decimals)
        uint128 burnPerDay;
        uint128 orderPerDay; // AUSD (bids) and shares (asks) posted, both 6 decimals
        uint256 approveMax; // no standing unlimited approval: an upgraded spender could pull it all
    }

    uint256 internal constant NAV_PRICE = 10_000;
    bytes4 internal constant APPROVE = 0x095ea7b3; // approve(address,uint256)
    bytes4 internal constant EXACT_INPUT_SINGLE = 0x04e45aaf;
    bytes4 internal constant DEPOSIT_FOR_BURN = 0x8e0250ee;
    // postOrder(((uint8,address,uint256,uint256,uint256,address,address,uint256,bytes32),
    //   (address,address,uint256,uint256,uint256,bytes32,bytes),address,bytes),bool)
    bytes4 internal constant POST_ORDER = bytes4(
        keccak256(
            "postOrder(((uint8,address,uint256,uint256,uint256,address,address,uint256,bytes32),(address,address,uint256,uint256,uint256,bytes32,bytes),address,bytes),bool)"
        )
    );
    bytes4 internal constant CANCEL_ORDER = bytes4(
        keccak256(
            "cancelOrder(((uint8,address,uint256,uint256,uint256,address,address,uint256,bytes32),(address,address,uint256,uint256,uint256,bytes32,bytes),address,bytes))"
        )
    );

    function swapAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "swap"));
    }

    function burnAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "burn"));
    }

    function orderAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "order"));
    }

    /// Applies the whole policy. The caller must be the Roles owner (the deployer, before it hands ownership to
    /// the Safe).
    function apply_(IRoles roles, Policy memory p) internal {
        roles.enableModule(p.bot);
        bytes32[] memory keys = new bytes32[](1);
        keys[0] = p.roleKey;
        bool[] memory member = new bool[](1);
        member[0] = true;
        roles.assignRoles(p.bot, keys, member);
        bytes[] memory calls = scopeCalls(p, uint64(block.timestamp));
        for (uint256 i; i < calls.length; i++) {
            (bool ok, bytes memory ret) = address(roles).call(calls[i]);
            if (!ok) {
                assembly {
                    revert(add(ret, 32), mload(ret))
                }
            }
        }
    }

    /// Every Roles call that scopes the role and sets its allowances (full), in order. Idempotent: the Safe's
    /// owners re-apply them to change the policy (script/UpdatePolicy.s.sol); `apply_` runs them at deployment.
    function scopeCalls(Policy memory p, uint64 start) internal pure returns (bytes[] memory c) {
        // the policy refuses what it cannot bound: every cap must be set
        require(p.approveMax > 0 && p.orderPerDay > 0 && p.swapPerDay > 0 && p.burnPerDay > 0, "unbounded policy");
        bytes32 k = p.roleKey;
        c = new bytes[](16);
        address[] memory two = new address[](2);
        address[] memory one = new address[](1);
        uint256 i;

        c[i++] = abi.encodeCall(IRoles.scopeTarget, (k, p.usdc));
        two[0] = p.swapRouter;
        two[1] = p.tokenMessenger;
        c[i++] = _scope(k, p.usdc, APPROVE, approveTo(two, p.approveMax));

        c[i++] = abi.encodeCall(IRoles.scopeTarget, (k, p.ausd));
        two[0] = p.swapRouter;
        two[1] = p.matchingEngine;
        c[i++] = _scope(k, p.ausd, APPROVE, approveTo(two, p.approveMax));

        c[i++] = abi.encodeCall(IRoles.scopeTarget, (k, p.fundShares));
        one[0] = p.matchingEngine;
        c[i++] = _scope(k, p.fundShares, APPROVE, approveTo(one, p.approveMax));

        c[i++] = abi.encodeCall(IRoles.scopeTarget, (k, p.swapRouter));
        c[i++] = _scope(k, p.swapRouter, EXACT_INPUT_SINGLE, swap(p));

        c[i++] = abi.encodeCall(IRoles.scopeTarget, (k, p.matchingEngine));
        c[i++] = _scope(k, p.matchingEngine, POST_ORDER, order(p, true));
        c[i++] = _scope(k, p.matchingEngine, CANCEL_ORDER, order(p, false));

        c[i++] = abi.encodeCall(IRoles.scopeTarget, (k, p.tokenMessenger));
        c[i++] = burnScopeCall(p);

        uint64 day = 1 days;
        c[i++] = abi.encodeCall(
            IRoles.setAllowance, (swapAllowanceKey(k), p.swapPerDay, p.swapPerDay, p.swapPerDay, day, start)
        );
        c[i++] = abi.encodeCall(
            IRoles.setAllowance, (burnAllowanceKey(k), p.burnPerDay, p.burnPerDay, p.burnPerDay, day, start)
        );
        c[i++] = abi.encodeCall(
            IRoles.setAllowance, (orderAllowanceKey(k), p.orderPerDay, p.orderPerDay, p.orderPerDay, day, start)
        );
        assert(i == c.length);
    }

    function _scope(bytes32 k, address target, bytes4 selector, ConditionFlat[] memory conditions)
        private
        pure
        returns (bytes memory)
    {
        return abi.encodeCall(IRoles.scopeFunction, (k, target, selector, conditions, ExecutionOptions.None));
    }

    /// Roles call that points the bot's CCTP burns at `p.adapter` (a redeployed Stellar adapter). Only the Roles
    /// owner can make it: the Safe, i.e. its owners' multisig.
    function burnScopeCall(Policy memory p) internal pure returns (bytes memory) {
        return abi.encodeCall(
            IRoles.scopeFunction, (p.roleKey, p.tokenMessenger, DEPOSIT_FOR_BURN, burn(p), ExecutionOptions.None)
        );
    }

    // ------------------------------------------------------------------ condition trees

    /// approve(spender, amount): spender is one of `spenders`, amount at most `max`.
    function approveTo(address[] memory spenders, uint256 max) internal pure returns (ConditionFlat[] memory c) {
        bytes memory cap = abi.encode(max + 1); // LessThan is strict
        if (spenders.length == 1) {
            c = new ConditionFlat[](3);
            c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
            c[1] = _n(0, ParameterType.Static, Operator.EqualTo, abi.encode(spenders[0]));
            c[2] = _n(0, ParameterType.Static, Operator.LessThan, cap);
            return c;
        }
        c = new ConditionFlat[](3 + spenders.length);
        c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
        c[1] = _n(0, ParameterType.None, Operator.Or, "");
        c[2] = _n(0, ParameterType.Static, Operator.LessThan, cap);
        for (uint256 i; i < spenders.length; i++) {
            c[3 + i] = _n(1, ParameterType.Static, Operator.EqualTo, abi.encode(spenders[i]));
        }
    }

    /// exactInputSingle((tokenIn, tokenOut, fee, recipient, amountIn, amountOutMinimum, sqrtPriceLimitX96)).
    function swap(Policy memory p) internal pure returns (ConditionFlat[] memory c) {
        c = new ConditionFlat[](13);
        c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
        c[1] = _n(0, ParameterType.Tuple, Operator.Matches, "");
        c[2] = _n(1, ParameterType.None, Operator.Or, ""); // tokenIn
        c[3] = _n(1, ParameterType.None, Operator.Or, ""); // tokenOut
        c[4] = _n(1, ParameterType.Static, Operator.EqualTo, abi.encode(uint256(p.swapFee)));
        c[5] = _n(1, ParameterType.Static, Operator.EqualToAvatar, ""); // recipient
        c[6] = _n(1, ParameterType.Static, Operator.WithinAllowance, abi.encode(swapAllowanceKey(p.roleKey)));
        c[7] = _n(1, ParameterType.Static, Operator.Custom, _custom(p.swapCondition, p.swapMaxLossBps)); // min out
        c[8] = _n(1, ParameterType.Static, Operator.Pass, ""); // sqrtPriceLimitX96
        c[9] = _n(2, ParameterType.Static, Operator.EqualTo, abi.encode(p.usdc));
        c[10] = _n(2, ParameterType.Static, Operator.EqualTo, abi.encode(p.ausd));
        c[11] = _n(3, ParameterType.Static, Operator.EqualTo, abi.encode(p.usdc));
        c[12] = _n(3, ParameterType.Static, Operator.EqualTo, abi.encode(p.ausd));
    }

    /// postOrder(SignedOrder, bool deposit) when `withDeposit`, else cancelOrder(SignedOrder), with
    /// SignedOrder = (Order, ERC3009Data, address signer, bytes signature),
    /// Order = (orderType, instrument, trancheId, amount, price, payer, receiver, expiry, salt),
    /// ERC3009Data = (from, to, value, validAfter, validBefore, nonce, bytes signature).
    function order(Policy memory p, bool withDeposit) internal pure returns (ConditionFlat[] memory c) {
        uint8 d = withDeposit ? 1 : 0; // the deposit flag is a second top-level parameter
        c = new ConditionFlat[](22 + d);
        c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
        c[1] = _n(0, ParameterType.Tuple, Operator.Matches, ""); // SignedOrder
        if (withDeposit) c[2] = _n(0, ParameterType.Static, Operator.Pass, ""); // deposit
        uint8 o = 2 + d; // Order
        uint8 e = 3 + d; // ERC3009Data
        c[o] = _n(1, ParameterType.Tuple, Operator.Matches, "");
        c[e] = _n(1, ParameterType.Tuple, Operator.Matches, "");
        c[4 + d] = _n(1, ParameterType.Static, Operator.Pass, ""); // signer (unused: the payer posts)
        c[5 + d] = _n(1, ParameterType.Dynamic, Operator.Pass, ""); // signature (unused)
        uint8 f = 6 + d; // Order fields
        c[f + 0] = _n(o, ParameterType.Static, Operator.Pass, ""); // orderType: BID or ASK
        c[f + 1] = _n(o, ParameterType.Static, Operator.EqualTo, abi.encode(p.fundShares)); // instrument
        c[f + 2] = _n(o, ParameterType.Static, Operator.EqualTo, abi.encode(uint256(0))); // trancheId
        // amount: posting counts against the daily order allowance, cancelling does not
        c[f + 3] = withDeposit
            ? _n(o, ParameterType.Static, Operator.WithinAllowance, abi.encode(orderAllowanceKey(p.roleKey)))
            : _n(o, ParameterType.Static, Operator.Pass, "");
        c[f + 4] = _n(o, ParameterType.Static, Operator.EqualTo, abi.encode(NAV_PRICE)); // price = NAV
        c[f + 5] = _n(o, ParameterType.Static, Operator.EqualToAvatar, ""); // payer
        c[f + 6] = _n(o, ParameterType.Static, Operator.EqualToAvatar, ""); // receiver
        c[f + 7] = _n(o, ParameterType.Static, Operator.Pass, ""); // expiry
        c[f + 8] = _n(o, ParameterType.Static, Operator.Pass, ""); // salt
        uint8 g = f + 9; // ERC3009Data fields
        c[g + 0] = _n(e, ParameterType.Static, Operator.EqualTo, abi.encode(address(0))); // from: no 3009 funding
        for (uint8 i = 1; i < 6; i++) {
            c[g + i] = _n(e, ParameterType.Static, Operator.Pass, ""); // to, value, validAfter, validBefore, nonce
        }
        c[g + 6] = _n(e, ParameterType.Dynamic, Operator.Pass, ""); // signature
    }

    /// depositForBurn(amount, destinationDomain, mintRecipient, burnToken, destinationCaller, maxFee,
    /// minFinalityThreshold).
    function burn(Policy memory p) internal pure returns (ConditionFlat[] memory c) {
        c = new ConditionFlat[](8);
        c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
        c[1] = _n(0, ParameterType.Static, Operator.WithinAllowance, abi.encode(burnAllowanceKey(p.roleKey)));
        c[2] = _n(0, ParameterType.Static, Operator.EqualTo, abi.encode(uint256(p.stellarDomain)));
        c[3] = _n(0, ParameterType.Static, Operator.EqualTo, abi.encode(p.adapter)); // mintRecipient
        c[4] = _n(0, ParameterType.Static, Operator.EqualTo, abi.encode(p.usdc)); // burnToken
        c[5] = _n(0, ParameterType.Static, Operator.EqualTo, abi.encode(p.adapter)); // destinationCaller
        c[6] = _n(0, ParameterType.Static, Operator.Custom, _custom(p.burnCondition, p.burnMaxFeeBps)); // maxFee
        c[7] = _n(0, ParameterType.Static, Operator.Pass, ""); // minFinalityThreshold
    }

    function _n(uint8 parent, ParameterType t, Operator op, bytes memory v)
        private
        pure
        returns (ConditionFlat memory)
    {
        return ConditionFlat({parent: parent, paramType: t, operator: op, compValue: v});
    }

    /// compValue of a Custom node: the condition contract (20 bytes) then `extra` (12 bytes).
    function _custom(address condition, uint16 bps) private pure returns (bytes memory) {
        return abi.encodePacked(condition, bytes12(uint96(bps)));
    }
}
