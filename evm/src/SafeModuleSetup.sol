// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {ISafe} from "./interfaces/IRoles.sol";

/// Delegatecalled by `Safe.setup` (its `to`/`data`) to enable a module at creation: inside the delegatecall
/// `address(this)` is the new Safe, so the call to its own `enableModule` passes the `authorized` check.
/// This removes the chicken-and-egg of predicting the Safe's address, and needs no owner signature.
/// Stateless; only meaningful through a delegatecall from a Safe being set up.
contract SafeModuleSetup {
    function enableModule(address module) external {
        ISafe(address(this)).enableModule(module);
    }
}
