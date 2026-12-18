// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {ICustomCondition, Operation} from "../interfaces/IRoles.sol";

interface IDecimals {
    function decimals() external view returns (uint8);
}

/// Zodiac Roles v2 custom condition (operator 22) for `exactInputSingle` on Uniswap's SwapRouter02, between two
/// stablecoins with the same decimals: the swap is allowed only if its `amountOutMinimum` is at least `amountIn`
/// less `maxLossBps` (the 12-byte `extra`, low 16 bits), i.e. 1:1 minus a tolerance, and only between the two
/// tokens fixed at deployment.
///
/// Why: Roles can pin the tokens and the recipient, but not relate two parameters. Without this, a leaked bot
/// key could swap the treasury's stablecoins with no minimum output into a pool it has pushed off peg and buy
/// them back: theft by price, not by transfer. With it, the worst a leaked key does is `maxLossBps` per swap,
/// within the role's swap allowance.
///
/// No owner, nothing settable; `check` never reverts, any refusal is `(false, reason)`.
contract StableSwapMinOutCondition is ICustomCondition {
    error BadConfig();

    bytes32 public constant REASON_BAD_CALL = "SWAP_BAD_CALL";
    bytes32 public constant REASON_BAD_TOKENS = "SWAP_BAD_TOKENS";
    bytes32 public constant REASON_BAD_EXTRA = "SWAP_BAD_EXTRA";
    bytes32 public constant REASON_MIN_OUT = "SWAP_MIN_OUT_TOO_LOW";

    /// exactInputSingle((address tokenIn, address tokenOut, uint24 fee, address recipient, uint256 amountIn,
    /// uint256 amountOutMinimum, uint160 sqrtPriceLimitX96)): one static tuple, 7 words after the selector.
    bytes4 public constant EXACT_INPUT_SINGLE = 0x04e45aaf;
    uint256 private constant BPS = 10_000;

    address public immutable TOKEN_A;
    address public immutable TOKEN_B;

    constructor(address tokenA, address tokenB) {
        if (tokenA == address(0) || tokenB == address(0) || tokenA == tokenB) revert BadConfig();
        if (IDecimals(tokenA).decimals() != IDecimals(tokenB).decimals()) revert BadConfig();
        TOKEN_A = tokenA;
        TOKEN_B = tokenB;
    }

    function check(address, uint256 value, bytes calldata data, Operation operation, uint256, uint256, bytes12 extra)
        external
        view
        returns (bool, bytes32)
    {
        if (value != 0 || operation != Operation.Call || data.length < 4 + 7 * 32) return (false, REASON_BAD_CALL);
        if (bytes4(data[:4]) != EXACT_INPUT_SINGLE) return (false, REASON_BAD_CALL);

        uint256 tokenIn = _word(data, 0);
        uint256 tokenOut = _word(data, 1);
        uint256 a = uint160(TOKEN_A);
        uint256 b = uint160(TOKEN_B);
        if (!((tokenIn == a && tokenOut == b) || (tokenIn == b && tokenOut == a))) return (false, REASON_BAD_TOKENS);

        uint256 maxLossBps = uint16(uint96(extra));
        if (maxLossBps >= BPS || uint96(extra) >> 16 != 0) return (false, REASON_BAD_EXTRA);

        uint256 amountIn = _word(data, 4);
        uint256 minOut = _word(data, 5);
        // amountIn * BPS overflows only for absurd amounts: refuse them. A minimum too large to scale is above
        // any bound (the swap itself will fail, harmlessly).
        if (amountIn > type(uint256).max / BPS) return (false, REASON_MIN_OUT);
        if (minOut <= type(uint256).max / BPS && minOut * BPS < amountIn * (BPS - maxLossBps)) {
            return (false, REASON_MIN_OUT);
        }
        return (true, bytes32(0));
    }

    function _word(bytes calldata data, uint256 i) private pure returns (uint256) {
        return uint256(bytes32(data[4 + 32 * i:4 + 32 * (i + 1)]));
    }
}
