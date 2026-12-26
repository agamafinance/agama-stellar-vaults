// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Test} from "forge-std/Test.sol";
import {IRoles, ISafe, Operation} from "../src/interfaces/IRoles.sol";
import {TreasuryPolicy} from "../src/TreasuryPolicy.sol";
import {TreasuryDeploy} from "../src/TreasuryDeploy.sol";
import {SafeOwners} from "../src/SafeOwners.sol";
import {SepoliaAddresses as A} from "../script/SepoliaAddresses.sol";

interface IERC20 {
    function balanceOf(address) external view returns (uint256);
    function transfer(address, uint256) external returns (bool);
    function approve(address, uint256) external returns (bool);
    function allowance(address, address) external view returns (uint256);
}

interface IKyc {
    function mint(address to, uint256 id) external;
    function ownerOf(uint256 id) external view returns (address);
}

interface IOracle {
    function updateFundNav(address vault, uint256 nav) external;
}

interface IMasterVault {
    function getFundAdminNav() external view returns (uint256);
}

struct Order {
    uint8 orderType;
    address instrument;
    uint256 trancheId;
    uint256 amount;
    uint256 price;
    address payer;
    address receiver;
    uint256 expiry;
    bytes32 salt;
}

struct ERC3009Data {
    address from;
    address to;
    uint256 value;
    uint256 validAfter;
    uint256 validBefore;
    bytes32 nonce;
    bytes signature;
}

struct SignedOrder {
    Order order;
    ERC3009Data erc3009Data;
    address signer;
    bytes signature;
}

struct MatchingOrder {
    SignedOrder signedOrder;
    uint256 fillAmount;
}

interface IEngine {
    function postOrder(SignedOrder calldata, bool) external returns (bytes32);
    function cancelOrder(SignedOrder calldata) external;
    function matchOrders(MatchingOrder calldata, MatchingOrder calldata) external;
    function engineState() external view returns (uint8);
    function setEngineState() external;
    function setApprovedSigner(address, bool) external;
    function withdrawToken(address, uint256) external;
}

interface IRouter {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }

    function exactInputSingle(ExactInputSingleParams calldata) external payable returns (uint256);
}

interface ITokenMessenger {
    function depositForBurn(uint256, uint32, bytes32, address, bytes32, uint256, uint32) external;
}

/// Deploys the treasury on a Sepolia fork against the partner's dedicated set, the Uniswap pool and CCTP, runs a
/// full cycle as the bot through Roles, and checks that every way out of the policy is refused.
interface IPool {
    function slot0() external view returns (uint160, int24, uint16, uint16, uint16, uint8, bool);
    function token0() external view returns (address);
    function token1() external view returns (address);
}

/// Skipped unless SEPOLIA_RPC_URL is set.
contract TreasuryForkTest is Test {
    bytes32 constant ROLE = "agama-cycle";
    address constant POOL = 0x701070BFc2e2373608F8f3052beD002D3F285674; // AUSD/USDC, fee 100, the dedicated set's
    uint8 constant BID = 0;
    uint8 constant ASK = 1;

    address bot = makeAddr("bot");
    address attacker = makeAddr("attacker");
    address[] owners;
    uint256[] ownerKeys;
    TreasuryDeploy.Deployed d;
    TreasuryPolicy.Policy p;
    IRoles roles;
    address safe;
    bool forked;

    function setUp() public {
        string memory rpc = vm.envOr("SEPOLIA_RPC_URL", string(""));
        if (bytes(rpc).length == 0) return;
        vm.createSelectFork(rpc);
        forked = true;

        for (uint256 i = 1; i <= 3; i++) {
            (address o, uint256 k) = makeAddrAndKey(string.concat("owner", vm.toString(i)));
            owners.push(o);
            ownerKeys.push(k);
        }
        p = A.policy(ROLE, bot);
        d = TreasuryDeploy.deploy(A.infra(), owners, 2, p, uint256(keccak256("agama-treasury-test")), address(this));
        p.swapCondition = d.swapCondition;
        p.burnCondition = d.burnCondition;
        roles = IRoles(d.roles);
        safe = d.safe;
        TreasuryDeploy.check(d, owners, 2, bot);

        // The partner's operator (Agama's testnet account on the dedicated set) KYCs the Safe. The USDC is
        // dealt: the operator's live Sepolia balance moves with testnet use.
        vm.prank(A.PARTNER_OPERATOR);
        IKyc(A.KYC).mint(safe, uint256(uint160(safe)));
        deal(A.USDC, safe, 2_000e6);
        _poolAtPar();
    }

    /// The live testnet pool drifts with use, past the 10 bps a swap may lose. Swaps it back to 1:1 on the fork.
    function _poolAtPar() internal {
        (uint160 price,,,,,,) = IPool(POOL).slot0();
        uint160 par = uint160(1 << 96); // both tokens have 6 decimals
        if (price == par) return;
        // over par, token0 is sold until the price is back; under it, token1
        address tin = price > par ? IPool(POOL).token0() : IPool(POOL).token1();
        address tout = tin == A.USDC ? A.AUSD : A.USDC;
        uint256 amount = 10_000_000e6;
        deal(tin, address(this), amount);
        IERC20(tin).approve(A.SWAP_ROUTER, amount);
        IRouter(A.SWAP_ROUTER)
            .exactInputSingle(IRouter.ExactInputSingleParams(tin, tout, 100, address(this), amount, 0, par));
        (price,,,,,,) = IPool(POOL).slot0();
        assertEq(price, par, "pool at par");
    }

    modifier onlyFork() {
        vm.skip(!forked);
        _;
    }

    // ------------------------------------------------------------------ helpers

    function _exec(address to, bytes memory data) internal {
        vm.prank(bot);
        roles.execTransactionWithRole(to, 0, data, Operation.Call, ROLE, true);
    }

    // Roles' PermissionChecker.Status values, from the verified source of the v2.1 mastercopy
    uint8 constant DELEGATECALL_NOT_ALLOWED = 1;
    uint8 constant TARGET_NOT_ALLOWED = 2;
    uint8 constant FUNCTION_NOT_ALLOWED = 3;
    uint8 constant OR_VIOLATION = 5;
    uint8 constant PARAMETER_NOT_ALLOWED = 7;
    uint8 constant LESS_THAN_VIOLATION = 9; // ParameterGreaterThanAllowed
    uint8 constant CUSTOM_CONDITION_VIOLATION = 16;
    uint8 constant ALLOWANCE_EXCEEDED = 17;
    bytes4 constant CONDITION_VIOLATION = bytes4(keccak256("ConditionViolation(uint8,bytes32)"));
    bytes4 constant NOT_AUTHORIZED = bytes4(keccak256("NotAuthorized(address)"));

    /// The bot's call is refused by Roles itself, for `status`: not by the target failing downstream.
    function _denied(address to, uint256 value, bytes memory data, Operation op, uint8 status) internal {
        vm.prank(bot);
        try roles.execTransactionWithRole(to, value, data, op, ROLE, true) {
            revert("allowed");
        } catch (bytes memory err) {
            assertEq(bytes4(err), CONDITION_VIOLATION, "not a Roles condition violation");
            (uint8 st,) = abi.decode(_tail(err), (uint8, bytes32));
            assertEq(st, status, "status");
        }
    }

    function _denied(address to, bytes memory data, uint8 status) internal {
        _denied(to, 0, data, Operation.Call, status);
    }

    function _tail(bytes memory err) internal pure returns (bytes memory t) {
        t = new bytes(err.length - 4);
        for (uint256 i; i < t.length; i++) {
            t[i] = err[i + 4];
        }
    }

    function _swapData(address tin, address tout, address recipient, uint256 amount, uint256 minOut)
        internal
        pure
        returns (bytes memory)
    {
        return abi.encodeCall(
            IRouter.exactInputSingle, (IRouter.ExactInputSingleParams(tin, tout, 100, recipient, amount, minOut, 0))
        );
    }

    function _order(uint8 side, uint256 amount, uint256 price, address payer, address receiver)
        internal
        view
        returns (SignedOrder memory s)
    {
        s.order = Order(
            side,
            A.MASTER_VAULT,
            0,
            amount,
            price,
            payer,
            receiver,
            block.timestamp + 3600,
            keccak256(abi.encode(side, amount, block.timestamp))
        );
    }

    function _toState(uint8 target) internal {
        if (IEngine(A.ENGINE).engineState() != target) {
            vm.prank(A.PARTNER_OPERATOR);
            IEngine(A.ENGINE).setEngineState();
        }
        assertEq(IEngine(A.ENGINE).engineState(), target);
    }

    function _freshNav() internal {
        vm.warp(block.timestamp + 301); // staging oracle week: 300 s, one NAV per week
        uint256 nav = IMasterVault(A.MASTER_VAULT).getFundAdminNav();
        vm.prank(A.PARTNER_OPERATOR);
        IOracle(A.ORACLE).updateFundNav(A.MASTER_VAULT, nav);
    }

    function _match(uint8 side, SignedOrder memory s) internal {
        _freshNav();
        _toState(2);
        MatchingOrder memory mine = MatchingOrder(s, s.order.amount);
        MatchingOrder memory empty;
        vm.prank(A.PARTNER_OPERATOR);
        if (side == BID) IEngine(A.ENGINE).matchOrders(mine, empty);
        else IEngine(A.ENGINE).matchOrders(empty, mine);
        _toState(1);
    }

    // ------------------------------------------------------------------ the happy path

    function test_fullCycleThroughRoles() public onlyFork {
        uint256 usdc0 = IERC20(A.USDC).balanceOf(safe);

        // swap 1,000 USDC to AUSD, 10 bps under 1:1
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 1_000e6)));
        _exec(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 1_000e6, 999e6));
        uint256 ausd = IERC20(A.AUSD).balanceOf(safe);
        assertGe(ausd, 999e6, "swap output");

        // funded BID at NAV, matched by the partner: shares land in the Safe
        _toState(1);
        SignedOrder memory bid = _order(BID, ausd, 10_000, safe, safe);
        _exec(A.AUSD, abi.encodeCall(IERC20.approve, (A.ENGINE, ausd)));
        _exec(A.ENGINE, abi.encodeCall(IEngine.postOrder, (bid, true)));
        _match(BID, bid);
        uint256 shares = IERC20(A.MASTER_VAULT).balanceOf(safe);
        assertGt(shares, 0, "shares");

        // ASK all of them back, swap the proceeds to USDC
        SignedOrder memory ask = _order(ASK, shares, 10_000, safe, safe);
        _exec(A.MASTER_VAULT, abi.encodeCall(IERC20.approve, (A.ENGINE, shares)));
        _exec(A.ENGINE, abi.encodeCall(IEngine.postOrder, (ask, true)));
        _match(ASK, ask);
        uint256 back = IERC20(A.AUSD).balanceOf(safe);
        assertGt(back, 0, "ask proceeds");
        _exec(A.AUSD, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, back)));
        _exec(A.SWAP_ROUTER, _swapData(A.AUSD, A.USDC, safe, back, (back * 9_990 + 9_999) / 10_000)); // rounded up

        // burn to the Agama adapter on Stellar, fast finality, fee <= 3 bps
        uint256 usdc = IERC20(A.USDC).balanceOf(safe);
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.TOKEN_MESSENGER, usdc)));
        _exec(
            A.TOKEN_MESSENGER,
            abi.encodeCall(
                ITokenMessenger.depositForBurn,
                (usdc, A.STELLAR_DOMAIN, A.ADAPTER, A.USDC, A.ADAPTER, usdc / 10_000 + 1, 1000)
            )
        );
        assertEq(IERC20(A.USDC).balanceOf(safe), 0, "all burned");
        assertLt(usdc0 - usdc, 2e6, "round trip costs under 0.1%");
    }

    // ------------------------------------------------------------------ everything else is refused

    function test_onlyRoleMembers() public onlyFork {
        vm.prank(attacker);
        vm.expectRevert(abi.encodeWithSelector(NOT_AUTHORIZED, attacker)); // not an enabled module of Roles
        roles.execTransactionWithRole(
            A.USDC, 0, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 1)), Operation.Call, ROLE, true
        );
    }

    function test_noTransfersNoForeignApprovals() public onlyFork {
        _denied(A.USDC, abi.encodeCall(IERC20.transfer, (attacker, 1)), FUNCTION_NOT_ALLOWED);
        _denied(A.AUSD, abi.encodeCall(IERC20.transfer, (attacker, 1)), FUNCTION_NOT_ALLOWED);
        _denied(A.MASTER_VAULT, abi.encodeCall(IERC20.transfer, (attacker, 1)), FUNCTION_NOT_ALLOWED);
        _denied(A.USDC, abi.encodeCall(IERC20.approve, (attacker, 1)), OR_VIOLATION);
        _denied(A.AUSD, abi.encodeCall(IERC20.approve, (attacker, 1)), OR_VIOLATION);
        _denied(A.MASTER_VAULT, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 1)), PARAMETER_NOT_ALLOWED);
        _denied(A.USDC, abi.encodeCall(IERC20.approve, (A.ENGINE, 1)), OR_VIOLATION); // USDC: router, CCTP only
        bytes memory ok = abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 1));
        _denied(A.USDC, 0, ok, Operation.DelegateCall, DELEGATECALL_NOT_ALLOWED);
        vm.deal(safe, 1 ether);
        _denied(attacker, 1 ether, "", Operation.Call, TARGET_NOT_ALLOWED);
        _denied(A.USDC, 1, ok, Operation.Call, 4); // SendNotAllowed: no ETH, even to a scoped target
    }

    /// A swap that breaks any constraint matches neither direction's branch: OrViolation.
    function test_swapGuards() public onlyFork {
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 1_000e6)));
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, attacker, 100e6, 100e6), OR_VIOLATION); // recipient
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 100e6, 0), OR_VIOLATION); // no minimum
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 100e6, 99.6e6), OR_VIOLATION); // 40 bps
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 100e6, 99.7e6), OR_VIOLATION); // 30 bps
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.MASTER_VAULT, safe, 100e6, 100e6), OR_VIOLATION); // token
        _exec(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 100e6, 99.9e6)); // 10 bps under: the cap, allowed
        bytes memory otherFee = abi.encodeCall(
            IRouter.exactInputSingle, (IRouter.ExactInputSingleParams(A.USDC, A.AUSD, 3000, safe, 1e6, 1e6, 0))
        );
        _denied(A.SWAP_ROUTER, otherFee, OR_VIOLATION);
    }

    function test_swapAllowanceCapsTheDailyVolume() public onlyFork {
        // the owners (the Safe) lower the daily USDC -> AUSD allowance to 1,500 for the test
        vm.prank(safe);
        roles.setAllowance(
            TreasuryPolicy.swapInAllowanceKey(ROLE), 1_500e6, 1_500e6, 1_500e6, 1 days, uint64(block.timestamp)
        );
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, p.approveMax)));
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 1_501e6, 1_501e6), OR_VIOLATION);
        _exec(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 1_000e6, 999e6));
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 600e6, 600e6), OR_VIOLATION); // 500 left
        vm.warp(block.timestamp + 1 days + 1);
        _exec(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 600e6, 599.4e6)); // refilled
    }

    /// Money coming out of the fund has its own allowances: a day of subscriptions (USDC -> AUSD swaps, BIDs)
    /// that uses theirs up does not hold back an exit (ASK, AUSD -> USDC swap) until the next day.
    function test_subscriptionsDoNotHoldExitsBack() public onlyFork {
        // a first subscription, matched: the Safe holds shares
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 1_000e6)));
        _exec(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 1_000e6, 999e6));
        uint256 ausd = IERC20(A.AUSD).balanceOf(safe);
        _toState(1);
        SignedOrder memory bid = _order(BID, ausd, 10_000, safe, safe);
        _exec(A.AUSD, abi.encodeCall(IERC20.approve, (A.ENGINE, ausd)));
        _exec(A.ENGINE, abi.encodeCall(IEngine.postOrder, (bid, true)));
        _match(BID, bid);
        uint256 shares = IERC20(A.MASTER_VAULT).balanceOf(safe);
        assertGt(shares, 0, "shares");

        // the subscription side is used up for the day
        vm.startPrank(safe);
        roles.setAllowance(TreasuryPolicy.swapInAllowanceKey(ROLE), 0, 0, 0, 1 days, uint64(block.timestamp));
        roles.setAllowance(TreasuryPolicy.bidAllowanceKey(ROLE), 0, 0, 0, 1 days, uint64(block.timestamp));
        vm.stopPrank();
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 500e6)));
        _denied(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 500e6, 500e6), OR_VIOLATION);
        _denied(A.ENGINE, abi.encodeCall(IEngine.postOrder, (_order(BID, 1e6, 10_000, safe, safe), true)), OR_VIOLATION);

        // the exit still goes through: ASK at NAV, matched, swapped back to USDC
        SignedOrder memory ask = _order(ASK, shares, 10_000, safe, safe);
        _exec(A.MASTER_VAULT, abi.encodeCall(IERC20.approve, (A.ENGINE, shares)));
        _exec(A.ENGINE, abi.encodeCall(IEngine.postOrder, (ask, true)));
        _match(ASK, ask);
        uint256 back = IERC20(A.AUSD).balanceOf(safe);
        assertGt(back, 0, "ask proceeds");
        _exec(A.AUSD, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, back)));
        _exec(A.SWAP_ROUTER, _swapData(A.AUSD, A.USDC, safe, back, (back * 9_990 + 9_999) / 10_000));

        // and the exit side is capped on its own
        vm.prank(safe);
        roles.setAllowance(TreasuryPolicy.askAllowanceKey(ROLE), 0, 0, 0, 1 days, uint64(block.timestamp));
        _denied(A.ENGINE, abi.encodeCall(IEngine.postOrder, (_order(ASK, 1, 10_000, safe, safe), true)), OR_VIOLATION);
    }

    /// No standing unlimited approval: the spenders are the partner's upgradeable contracts and the router.
    function test_approvalsAreCapped() public onlyFork {
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, p.approveMax)));
        _denied(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, p.approveMax + 1)), LESS_THAN_VIOLATION);
        _denied(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, type(uint256).max)), LESS_THAN_VIOLATION);
        _denied(A.AUSD, abi.encodeCall(IERC20.approve, (A.ENGINE, type(uint256).max)), LESS_THAN_VIOLATION);
        _denied(A.MASTER_VAULT, abi.encodeCall(IERC20.approve, (A.ENGINE, type(uint256).max)), LESS_THAN_VIOLATION);
        _exec(A.MASTER_VAULT, abi.encodeCall(IERC20.approve, (A.ENGINE, 0))); // revoking stays possible
    }

    /// Posting counts against a daily order allowance (a stolen key cannot sell every share at once and trip
    /// the Stellar-side reconciliation); cancelling does not.
    function test_orderAllowanceCapsDailyPosts() public onlyFork {
        vm.prank(safe);
        roles.setAllowance(TreasuryPolicy.bidAllowanceKey(ROLE), 150e6, 150e6, 150e6, 1 days, uint64(block.timestamp));
        vm.startPrank(A.PARTNER_OPERATOR);
        IERC20(A.AUSD).transfer(safe, 300e6);
        vm.stopPrank();
        _toState(1);
        _exec(A.AUSD, abi.encodeCall(IERC20.approve, (A.ENGINE, 300e6)));
        SignedOrder memory first = _order(BID, 100e6, 10_000, safe, safe);
        _exec(A.ENGINE, abi.encodeCall(IEngine.postOrder, (first, true)));
        vm.warp(block.timestamp + 1);
        _denied(
            A.ENGINE, abi.encodeCall(IEngine.postOrder, (_order(BID, 100e6, 10_000, safe, safe), true)), OR_VIOLATION
        );
        _exec(A.ENGINE, abi.encodeCall(IEngine.cancelOrder, (first)));
    }

    /// The owners re-apply the whole policy (script/UpdatePolicy.s.sol): one Safe transaction per Roles call,
    /// two signatures each. The bot keeps working afterwards.
    function test_ownersReapplyThePolicy() public onlyFork {
        bytes[] memory calls = TreasuryPolicy.scopeCalls(p, uint64(block.timestamp));
        uint256[] memory two = new uint256[](2);
        two[0] = ownerKeys[0];
        two[1] = ownerKeys[1];
        for (uint256 i; i < calls.length; i++) {
            bytes memory sigs = SafeOwners.signatures(ISafe(safe), address(roles), calls[i], two);
            assertTrue(SafeOwners.exec(ISafe(safe), address(roles), calls[i], sigs));
        }
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.SWAP_ROUTER, 100e6)));
        _exec(A.SWAP_ROUTER, _swapData(A.USDC, A.AUSD, safe, 100e6, 99.9e6));
        _denied(A.USDC, abi.encodeCall(IERC20.transfer, (attacker, 1)), FUNCTION_NOT_ALLOWED);
    }

    /// A post that breaks any order constraint matches neither the BID nor the ASK branch: OrViolation.
    function test_orderGuards() public onlyFork {
        _toState(1);
        _exec(A.AUSD, abi.encodeCall(IERC20.approve, (A.ENGINE, 1_000e6)));
        _denied(
            A.ENGINE, abi.encodeCall(IEngine.postOrder, (_order(BID, 100e6, 10_001, safe, safe), true)), OR_VIOLATION
        );
        _denied(
            A.ENGINE, abi.encodeCall(IEngine.postOrder, (_order(ASK, 100e6, 9_999, safe, safe), true)), OR_VIOLATION
        );
        _denied(
            A.ENGINE,
            abi.encodeCall(IEngine.postOrder, (_order(BID, 100e6, 10_000, safe, attacker), true)),
            OR_VIOLATION
        );
        _denied(
            A.ENGINE,
            abi.encodeCall(IEngine.postOrder, (_order(BID, 100e6, 10_000, attacker, safe), true)),
            OR_VIOLATION
        );
        SignedOrder memory otherFund = _order(BID, 100e6, 10_000, safe, safe);
        otherFund.order.instrument = A.AUSD;
        _denied(A.ENGINE, abi.encodeCall(IEngine.postOrder, (otherFund, true)), OR_VIOLATION);
        SignedOrder memory funded3009 = _order(BID, 100e6, 10_000, safe, safe);
        funded3009.erc3009Data.from = attacker;
        _denied(A.ENGINE, abi.encodeCall(IEngine.postOrder, (funded3009, true)), PARAMETER_NOT_ALLOWED); // outside the Or
        // the Safe's signer set and its engine balance stay with the owners
        _denied(A.ENGINE, abi.encodeCall(IEngine.setApprovedSigner, (attacker, true)), FUNCTION_NOT_ALLOWED);
        _denied(A.ENGINE, abi.encodeCall(IEngine.withdrawToken, (A.AUSD, 1)), FUNCTION_NOT_ALLOWED);
    }

    function test_cancelOwnOrder() public onlyFork {
        vm.prank(A.PARTNER_OPERATOR);
        IERC20(A.AUSD).transfer(safe, 100e6);
        _toState(1);
        SignedOrder memory bid = _order(BID, 100e6, 10_000, safe, safe);
        _exec(A.AUSD, abi.encodeCall(IERC20.approve, (A.ENGINE, 100e6)));
        _exec(A.ENGINE, abi.encodeCall(IEngine.postOrder, (bid, true)));
        _exec(A.ENGINE, abi.encodeCall(IEngine.cancelOrder, (bid)));
    }

    function test_burnGuards() public onlyFork {
        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.TOKEN_MESSENGER, 1_000e6)));
        bytes32 elsewhere = bytes32(uint256(uint160(attacker)));
        bytes memory toAttacker = abi.encodeCall(
            ITokenMessenger.depositForBurn, (100e6, A.STELLAR_DOMAIN, elsewhere, A.USDC, A.ADAPTER, 0, 1000)
        );
        _denied(A.TOKEN_MESSENGER, toAttacker, PARAMETER_NOT_ALLOWED);
        bytes memory anyCaller = abi.encodeCall(
            ITokenMessenger.depositForBurn, (100e6, A.STELLAR_DOMAIN, A.ADAPTER, A.USDC, bytes32(0), 0, 1000)
        );
        _denied(A.TOKEN_MESSENGER, anyCaller, PARAMETER_NOT_ALLOWED);
        bytes memory otherChain =
            abi.encodeCall(ITokenMessenger.depositForBurn, (100e6, 6, A.ADAPTER, A.USDC, A.ADAPTER, 0, 1000));
        _denied(A.TOKEN_MESSENGER, otherChain, PARAMETER_NOT_ALLOWED);
        bytes memory greedyFee = abi.encodeCall(
            ITokenMessenger.depositForBurn, (100e6, A.STELLAR_DOMAIN, A.ADAPTER, A.USDC, A.ADAPTER, 40_000, 1000)
        ); // 4 bps, cap 3
        _denied(A.TOKEN_MESSENGER, greedyFee, CUSTOM_CONDITION_VIOLATION);
    }

    function test_onlyTheSafeChangesThePolicy() public onlyFork {
        vm.prank(bot);
        vm.expectRevert();
        roles.scopeTarget(ROLE, attacker);
        vm.expectRevert();
        roles.transferOwnership(attacker); // the deployer handed ownership over
        vm.prank(bot);
        vm.expectRevert();
        ISafe(safe).execTransaction(attacker, 0, "", Operation.Call, 0, 0, 0, address(0), payable(address(0)), "");
        assertEq(roles.owner(), safe);
    }

    /// After a Stellar redeploy, two owners re-point the bot's burns at the new adapter; one is not enough, and
    /// the old adapter is refused afterwards.
    function test_ownersRepointBurnsAtANewAdapter() public onlyFork {
        bytes32 next = keccak256("the redeployed adapter");
        TreasuryPolicy.Policy memory q = p;
        q.adapter = next;
        bytes memory data = TreasuryPolicy.burnScopeCall(q);

        uint256[] memory one = new uint256[](1);
        one[0] = ownerKeys[0];
        bytes memory sig1 = SafeOwners.signatures(ISafe(safe), address(roles), data, one);
        vm.expectRevert(bytes("GS020")); // signatures data too short: below the threshold
        SafeOwners.exec(ISafe(safe), address(roles), data, sig1);

        uint256[] memory two = new uint256[](2);
        two[0] = ownerKeys[2];
        two[1] = ownerKeys[0];
        bytes memory sig2 = SafeOwners.signatures(ISafe(safe), address(roles), data, two);
        assertTrue(SafeOwners.exec(ISafe(safe), address(roles), data, sig2));

        _exec(A.USDC, abi.encodeCall(IERC20.approve, (A.TOKEN_MESSENGER, 1_000e6)));
        _denied(
            A.TOKEN_MESSENGER,
            abi.encodeCall(
                ITokenMessenger.depositForBurn, (100e6, A.STELLAR_DOMAIN, A.ADAPTER, A.USDC, A.ADAPTER, 0, 1000)
            ),
            PARAMETER_NOT_ALLOWED
        );
        uint256 before = IERC20(A.USDC).balanceOf(safe);
        _exec(
            A.TOKEN_MESSENGER,
            abi.encodeCall(ITokenMessenger.depositForBurn, (100e6, A.STELLAR_DOMAIN, next, A.USDC, next, 0, 1000))
        );
        assertEq(IERC20(A.USDC).balanceOf(safe), before - 100e6);
    }
}
