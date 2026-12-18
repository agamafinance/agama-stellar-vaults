// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// Types and entry points of the Zodiac Roles Modifier v2 (mastercopy 0xf2964ce6…83d5 on Ethereum and Sepolia),
/// copied from its verified `contracts/Types.sol`: the numeric values of the enums are part of the ABI.
enum ParameterType {
    None,
    Static,
    Dynamic,
    Tuple,
    Array,
    Calldata,
    AbiEncoded
}

enum Operator {
    Pass, // 0
    And, // 1
    Or, // 2
    Nor, // 3
    _Placeholder04,
    Matches, // 5
    ArraySome, // 6
    ArrayEvery, // 7
    ArraySubset, // 8
    _Placeholder09,
    _Placeholder10,
    _Placeholder11,
    _Placeholder12,
    _Placeholder13,
    _Placeholder14,
    EqualToAvatar, // 15
    EqualTo, // 16
    GreaterThan, // 17
    LessThan, // 18
    SignedIntGreaterThan, // 19
    SignedIntLessThan, // 20
    Bitmask, // 21
    Custom, // 22
    _Placeholder23,
    _Placeholder24,
    _Placeholder25,
    _Placeholder26,
    _Placeholder27,
    WithinAllowance, // 28
    EtherWithinAllowance, // 29
    CallWithinAllowance, // 30
    _Placeholder31
}

enum ExecutionOptions {
    None,
    Send,
    DelegateCall,
    Both
}

enum Operation {
    Call,
    DelegateCall
}

/// One node of a condition tree, flattened breadth-first: `parent` is the index of the parent node (the root is
/// its own parent, index 0), and nodes are ordered so parents come first.
struct ConditionFlat {
    uint8 parent;
    ParameterType paramType;
    Operator operator;
    bytes compValue;
}

interface IRoles {
    function owner() external view returns (address);
    function avatar() external view returns (address);
    function target() external view returns (address);
    function transferOwnership(address newOwner) external;
    function setAvatar(address avatar) external;
    function setTarget(address target) external;
    function enableModule(address module) external;
    function isModuleEnabled(address module) external view returns (bool);
    function assignRoles(address module, bytes32[] calldata roleKeys, bool[] calldata memberOf) external;
    function scopeTarget(bytes32 roleKey, address targetAddress) external;
    function allowFunction(bytes32 roleKey, address targetAddress, bytes4 selector, ExecutionOptions options) external;
    function scopeFunction(
        bytes32 roleKey,
        address targetAddress,
        bytes4 selector,
        ConditionFlat[] memory conditions,
        ExecutionOptions options
    ) external;
    function setAllowance(
        bytes32 key,
        uint128 balance,
        uint128 maxRefill,
        uint128 refill,
        uint64 period,
        uint64 timestamp
    ) external;
    function allowances(bytes32 key)
        external
        view
        returns (uint128 refill, uint128 maxRefill, uint64 period, uint128 balance, uint64 timestamp);
    function execTransactionWithRole(
        address to,
        uint256 value,
        bytes calldata data,
        Operation operation,
        bytes32 roleKey,
        bool shouldRevert
    ) external returns (bool success);
}

/// Called by Roles for an `Operator.Custom` node: `data` is the whole calldata of the checked call (selector
/// included), `location`/`size` locate the node's parameter in it, `extra` is the low 12 bytes of `compValue`.
interface ICustomCondition {
    function check(
        address to,
        uint256 value,
        bytes calldata data,
        Operation operation,
        uint256 location,
        uint256 size,
        bytes12 extra
    ) external view returns (bool success, bytes32 reason);
}

interface IModuleProxyFactory {
    function deployModule(address masterCopy, bytes memory initializer, uint256 saltNonce)
        external
        returns (address proxy);
}

interface ISafe {
    function setup(
        address[] calldata owners,
        uint256 threshold,
        address to,
        bytes calldata data,
        address fallbackHandler,
        address paymentToken,
        uint256 payment,
        address payable paymentReceiver
    ) external;
    function execTransaction(
        address to,
        uint256 value,
        bytes calldata data,
        Operation operation,
        uint256 safeTxGas,
        uint256 baseGas,
        uint256 gasPrice,
        address gasToken,
        address payable refundReceiver,
        bytes memory signatures
    ) external payable returns (bool success);
    function getTransactionHash(
        address to,
        uint256 value,
        bytes calldata data,
        Operation operation,
        uint256 safeTxGas,
        uint256 baseGas,
        uint256 gasPrice,
        address gasToken,
        address refundReceiver,
        uint256 nonce
    ) external view returns (bytes32);
    function nonce() external view returns (uint256);
    function getOwners() external view returns (address[] memory);
    function getThreshold() external view returns (uint256);
    function isModuleEnabled(address module) external view returns (bool);
    function enableModule(address module) external;
    function getModulesPaginated(address start, uint256 pageSize)
        external
        view
        returns (address[] memory array, address next);
}

interface ISafeProxyFactory {
    function createProxyWithNonce(address singleton, bytes memory initializer, uint256 saltNonce)
        external
        returns (address proxy);
}
