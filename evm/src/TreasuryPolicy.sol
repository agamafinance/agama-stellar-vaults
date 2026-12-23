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
/// | swap router          | exactInputSingle   | USDC -> AUSD or AUSD -> USDC, fee tier fixed, recipient = Safe,      |
/// |                      |                    | amountIn within that direction's daily allowance (swapIn, swapOut),  |
/// |                      |                    | minimum out >= 1:1 - maxLoss (custom)                                |
/// | matching engine      | postOrder          | instrument = the fund, tranche 0, price = NAV (10000 bps), payer =   |
/// |                      |                    | receiver = Safe, no ERC-3009 funding, amount within that side's      |
/// |                      |                    | daily allowance (bid, ask)                                           |
/// | matching engine      | cancelOrder        | same order constraints                                               |
/// | CCTP TokenMessenger  | depositForBurn     | domain = Stellar, mintRecipient = destinationCaller = the Agama      |
/// |                      |                    | adapter, token = USDC, amount within the daily burn allowance,       |
/// |                      |                    | maxFee <= maxFeeBps of amount (custom)                               |
///
/// Everything else (transfers, approvals to anyone else, other functions, delegatecalls, ETH) is refused. Only
/// the Roles owner, the Safe itself (its owners' multisig), can change this.
///
/// The daily allowances are kept per direction: money going into the fund (swapIn, bid) and money coming out of
/// it (ask, swapOut, burn) never draw on the same one, so a day of subscriptions cannot hold an exit back until
/// the next day. The bot can do nothing it could not do before; each direction keeps its own daily cap.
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
        uint128 swapPerDay; // per direction (swapIn, swapOut), in token units (USDC and AUSD share decimals)
        uint128 burnPerDay;
        uint128 orderPerDay; // per side: AUSD posted in bids, shares posted in asks (both 6 decimals)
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

    /// USDC -> AUSD (subscriptions).
    function swapInAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "swapIn"));
    }

    /// AUSD -> USDC (redemptions).
    function swapOutAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "swapOut"));
    }

    function burnAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "burn"));
    }

    function bidAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "bid"));
    }

    function askAllowanceKey(bytes32 roleKey) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked(roleKey, "ask"));
    }

    /// Applies the whole policy. The caller must be the Roles owner (the deployer, before it hands ownership to
    /// the Safe).
    function apply_(IRoles roles, Policy memory p) internal {
        assign(roles, p);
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

    /// The bot's role alone: until `scopeCalls` runs, it allows no call at all.
    function assign(IRoles roles, Policy memory p) internal {
        roles.enableModule(p.bot);
        bytes32[] memory keys = new bytes32[](1);
        keys[0] = p.roleKey;
        bool[] memory member = new bool[](1);
        member[0] = true;
        roles.assignRoles(p.bot, keys, member);
    }

    /// Every Roles call that scopes the role and sets its allowances (full), in order. Idempotent: the Safe's
    /// owners re-apply them to change the policy (script/UpdatePolicy.s.sol); `apply_` runs them at deployment.
    function scopeCalls(Policy memory p, uint64 start) internal pure returns (bytes[] memory c) {
        // the policy refuses what it cannot bound: every cap must be set
        require(p.approveMax > 0 && p.orderPerDay > 0 && p.swapPerDay > 0 && p.burnPerDay > 0, "unbounded policy");
        bytes32 k = p.roleKey;
        c = new bytes[](18);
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
            IRoles.setAllowance, (swapInAllowanceKey(k), p.swapPerDay, p.swapPerDay, p.swapPerDay, day, start)
        );
        c[i++] = abi.encodeCall(
            IRoles.setAllowance, (swapOutAllowanceKey(k), p.swapPerDay, p.swapPerDay, p.swapPerDay, day, start)
        );
        c[i++] = abi.encodeCall(
            IRoles.setAllowance, (burnAllowanceKey(k), p.burnPerDay, p.burnPerDay, p.burnPerDay, day, start)
        );
        c[i++] = abi.encodeCall(
            IRoles.setAllowance, (bidAllowanceKey(k), p.orderPerDay, p.orderPerDay, p.orderPerDay, day, start)
        );
        c[i++] = abi.encodeCall(
            IRoles.setAllowance, (askAllowanceKey(k), p.orderPerDay, p.orderPerDay, p.orderPerDay, day, start)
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

    /// exactInputSingle((tokenIn, tokenOut, fee, recipient, amountIn, amountOutMinimum, sqrtPriceLimitX96)):
    /// one branch per direction, each with its own daily allowance on amountIn.
    function swap(Policy memory p) internal pure returns (ConditionFlat[] memory c) {
        c = new ConditionFlat[](18);
        c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
        c[1] = _n(0, ParameterType.None, Operator.Or, "");
        c[2] = _n(1, ParameterType.Tuple, Operator.Matches, ""); // USDC -> AUSD
        c[3] = _n(1, ParameterType.Tuple, Operator.Matches, ""); // AUSD -> USDC
        _swapBranch(c, 4, 2, p, p.usdc, p.ausd, swapInAllowanceKey(p.roleKey));
        _swapBranch(c, 11, 3, p, p.ausd, p.usdc, swapOutAllowanceKey(p.roleKey));
    }

    function _swapBranch(
        ConditionFlat[] memory c,
        uint256 at,
        uint8 parent,
        Policy memory p,
        address tokenIn,
        address tokenOut,
        bytes32 allowance
    ) private pure {
        c[at] = _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(tokenIn));
        c[at + 1] = _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(tokenOut));
        c[at + 2] = _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(uint256(p.swapFee)));
        c[at + 3] = _n(parent, ParameterType.Static, Operator.EqualToAvatar, ""); // recipient
        c[at + 4] = _n(parent, ParameterType.Static, Operator.WithinAllowance, abi.encode(allowance)); // amountIn
        c[at + 5] = _n(parent, ParameterType.Static, Operator.Custom, _custom(p.swapCondition, p.swapMaxLossBps));
        c[at + 6] = _n(parent, ParameterType.Static, Operator.Pass, ""); // sqrtPriceLimitX96
    }

    /// postOrder(SignedOrder, bool deposit) when `withDeposit`, else cancelOrder(SignedOrder), with
    /// SignedOrder = (Order, ERC3009Data, address signer, bytes signature),
    /// Order = (orderType, instrument, trancheId, amount, price, payer, receiver, expiry, salt),
    /// ERC3009Data = (from, to, value, validAfter, validBefore, nonce, bytes signature).
    /// Posting: one Order branch per side (BID, ASK), each with its own daily allowance on `amount`.
    /// Cancelling: either side, no allowance.
    function order(Policy memory p, bool withDeposit) internal pure returns (ConditionFlat[] memory c) {
        if (!withDeposit) {
            c = new ConditionFlat[](22);
            c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
            c[1] = _n(0, ParameterType.Tuple, Operator.Matches, ""); // SignedOrder
            c[2] = _n(1, ParameterType.Tuple, Operator.Matches, ""); // Order
            c[3] = _n(1, ParameterType.Tuple, Operator.Matches, ""); // ERC3009Data
            c[4] = _n(1, ParameterType.Static, Operator.Pass, ""); // signer (unused: the payer posts)
            c[5] = _n(1, ParameterType.Dynamic, Operator.Pass, ""); // signature (unused)
            _orderFields(c, 6, 2, p, Operator.Pass, 0, Operator.Pass, bytes32(0));
            _fundingFields(c, 15, 3);
            return c;
        }
        c = new ConditionFlat[](34);
        c[0] = _n(0, ParameterType.Calldata, Operator.Matches, "");
        c[1] = _n(0, ParameterType.Tuple, Operator.Matches, ""); // SignedOrder
        c[2] = _n(0, ParameterType.Static, Operator.Pass, ""); // deposit
        c[3] = _n(1, ParameterType.None, Operator.Or, ""); // Order: a BID or an ASK
        c[4] = _n(1, ParameterType.Tuple, Operator.Matches, ""); // ERC3009Data
        c[5] = _n(1, ParameterType.Static, Operator.Pass, ""); // signer (unused: the payer posts)
        c[6] = _n(1, ParameterType.Dynamic, Operator.Pass, ""); // signature (unused)
        c[7] = _n(3, ParameterType.Tuple, Operator.Matches, ""); // BID
        c[8] = _n(3, ParameterType.Tuple, Operator.Matches, ""); // ASK
        _fundingFields(c, 9, 4);
        _orderFields(c, 16, 7, p, Operator.EqualTo, 0, Operator.WithinAllowance, bidAllowanceKey(p.roleKey));
        _orderFields(c, 25, 8, p, Operator.EqualTo, 1, Operator.WithinAllowance, askAllowanceKey(p.roleKey));
    }

    /// The nine Order fields under `parent`, from `at`.
    function _orderFields(
        ConditionFlat[] memory c,
        uint256 at,
        uint8 parent,
        Policy memory p,
        Operator sideOp,
        uint256 side,
        Operator amountOp,
        bytes32 allowance
    ) private pure {
        // orderType: either side (cancel), or the branch's side (post)
        c[at] = sideOp == Operator.Pass
            ? _n(parent, ParameterType.Static, Operator.Pass, "")
            : _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(side));
        c[at + 1] = _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(p.fundShares)); // instrument
        c[at + 2] = _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(uint256(0))); // trancheId
        // amount: posting counts against its side's allowance, cancelling against none
        c[at + 3] = amountOp == Operator.Pass
            ? _n(parent, ParameterType.Static, Operator.Pass, "")
            : _n(parent, ParameterType.Static, Operator.WithinAllowance, abi.encode(allowance));
        c[at + 4] = _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(NAV_PRICE)); // price = NAV
        c[at + 5] = _n(parent, ParameterType.Static, Operator.EqualToAvatar, ""); // payer
        c[at + 6] = _n(parent, ParameterType.Static, Operator.EqualToAvatar, ""); // receiver
        c[at + 7] = _n(parent, ParameterType.Static, Operator.Pass, ""); // expiry
        c[at + 8] = _n(parent, ParameterType.Static, Operator.Pass, ""); // salt
    }

    /// The seven ERC3009Data fields under `parent`, from `at`: no ERC-3009 funding.
    function _fundingFields(ConditionFlat[] memory c, uint256 at, uint8 parent) private pure {
        c[at] = _n(parent, ParameterType.Static, Operator.EqualTo, abi.encode(address(0))); // from
        for (uint256 i = 1; i < 6; i++) {
            c[at + i] = _n(parent, ParameterType.Static, Operator.Pass, ""); // to, value, validAfter, validBefore, nonce
        }
        c[at + 6] = _n(parent, ParameterType.Dynamic, Operator.Pass, ""); // signature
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
