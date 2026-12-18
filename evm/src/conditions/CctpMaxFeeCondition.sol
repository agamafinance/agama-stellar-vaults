// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {ICustomCondition, Operation} from "../interfaces/IRoles.sol";

/// Zodiac Roles v2 custom condition (operator 22) for CCTP V2 `TokenMessengerV2.depositForBurn`: the burn is
/// allowed only if its `maxFee` is at most `maxFeeBps` of `amount` (the 12-byte `extra`, low 16 bits).
///
/// Why: Roles pins the destination domain, the recipient and the caller (the Agama adapter on Stellar), but a
/// fee is relative to the amount. Without this, a leaked bot key could burn with `maxFee` close to `amount`
/// and let a relayer it controls keep the difference. CCTP fast transfers cost ~1 bp; the cap sits above it.
///
/// No owner, nothing settable; `check` never reverts, any refusal is `(false, reason)`.
contract CctpMaxFeeCondition is ICustomCondition {
    bytes32 public constant REASON_BAD_CALL = "BURN_BAD_CALL";
    bytes32 public constant REASON_BAD_EXTRA = "BURN_BAD_EXTRA";
    bytes32 public constant REASON_FEE = "BURN_FEE_TOO_HIGH";

    /// depositForBurn(uint256 amount, uint32 destinationDomain, bytes32 mintRecipient, address burnToken,
    /// bytes32 destinationCaller, uint256 maxFee, uint32 minFinalityThreshold): 7 static words.
    bytes4 public constant DEPOSIT_FOR_BURN = 0x8e0250ee;
    uint256 private constant BPS = 10_000;

    function check(address, uint256 value, bytes calldata data, Operation operation, uint256, uint256, bytes12 extra)
        external
        pure
        returns (bool, bytes32)
    {
        if (value != 0 || operation != Operation.Call || data.length < 4 + 7 * 32) return (false, REASON_BAD_CALL);
        if (bytes4(data[:4]) != DEPOSIT_FOR_BURN) return (false, REASON_BAD_CALL);

        uint256 maxFeeBps = uint16(uint96(extra));
        if (maxFeeBps >= BPS || uint96(extra) >> 16 != 0) return (false, REASON_BAD_EXTRA);

        uint256 amount = uint256(bytes32(data[4:36]));
        uint256 maxFee = uint256(bytes32(data[4 + 5 * 32:4 + 6 * 32]));
        if (amount > type(uint256).max / BPS || maxFee > type(uint256).max / BPS) return (false, REASON_FEE);
        if (maxFee * BPS > amount * maxFeeBps) return (false, REASON_FEE);
        return (true, bytes32(0));
    }
}
