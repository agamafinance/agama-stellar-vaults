

<style>
.markdown-body table {min-width: 100%;width: 100%;display: table;}
thead {min-width: 100%;width: 100%;}
th {min-width: 60%;width: 60%;}
th:last-child {min-width: 20%;width: 20%;}
th:first-child {min-width: 20%;width: 20%;}
</style>



# Scout Report - Agama Stellar Vaults - 2026-12-10

Raw output, on the code of that day: before the asynchronous vault and without the Etherfuse adapter. The verdict on each
hit is in [`scout-triage.md`](scout-triage.md): one real finding, low, fixed.

## Summary

| <span style="color:green">Crate</span> | <span style="color:green">Status</span> | <span style="color:green">Critical</span> | <span style="color:green">Medium</span> | <span style="color:green">Minor</span> | <span style="color:green">Enhancement</span> | 
| - | - | - | - | - | - | 
| agama_allocation_engine | Analyzed | 2 | 5 | 0 | 1 | 
| agama_integration_tests | Analyzed | 0 | 0 | 0 | 1 | 
| agama_interfaces | Analyzed | 0 | 0 | 0 | 1 | 
| agama_oracle | Analyzed | 5 | 8 | 0 | 2 | 
| agama_private_credit_adapter | Analyzed | 19 | 3 | 0 | 7 | 
| agama_vault | Analyzed | 25 | 1 | 0 | 3 | 


Issues found:



- [Front Running](#front-running) (1 results) (Medium)

- [Soroban Version](#soroban-version) (15 results) (Enhancement)

- [Unsafe Unwrap](#unsafe-unwrap) (8 results) (Medium)

- [Dynamic Storage](#dynamic-storage) (1 results) (Medium)

- [Dos Unexpected Revert With Storage](#dos-unexpected-revert-with-storage) (5 results) (Medium)

- [Integer Overflow Or Underflow](#integer-overflow-or-underflow) (53 results) (Critical)



## MEV



### Front Running

**Impact:** Medium

**Issue:** The transferred amount should be checked against a minimum to prevent front-running

**Description:** This lint checks for potential front-running vulnerabilities in token transfers

[**Learn More**](Consider implementing a minimum amount check before the transfer)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 79 | contracts | [queue.rs:218:5 - 222:6](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |



## Best Practices



### Soroban Version

**Impact:** Enhancement

**Issue:** Use the latest version of Soroban

**Description:** Using a older version of Soroban can be dangerous, as it may have bugs or security issues. Use the latest version available.

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/soroban/soroban-version)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 0 | tests | [lib.rs:1:1 - 1:1](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/tests/integration/src/lib.rs) |
| 1 | crates | [lib.rs:1:1 - 1:1](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/crates/agama-interfaces/src/lib.rs) |
| 2 | contracts | [lib.rs:1:1 - 1:1](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 17 | contracts | [lib.rs:1:1 - 1:1](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |
| 25 | adapters | [lib.rs:1:1 - 1:1](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 54 | contracts | [lib.rs:1:1 - 1:1](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/lib.rs) |


### Storage Change Events

**Impact:** Enhancement

**Issue:** Consider emiting an event when storage is modified

**Description:** Emiting an event when storage changes is a good practice to make the contracts more transparent and usable to its clients and observers

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/soroban/storage-change-events)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 16 | contracts | [lib.rs:399:5 - 399:92](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 48 | adapters | [lib.rs:583:5 - 583:63](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 49 | adapters | [lib.rs:566:5 - 566:66](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 50 | adapters | [lib.rs:608:5 - 608:88](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 51 | adapters | [lib.rs:477:5 - 477:43](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 52 | adapters | [lib.rs:548:5 - 548:49](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 53 | adapters | [lib.rs:656:5 - 656:59](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 81 | contracts | [lib.rs:135:5 - 135:43](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/lib.rs) |
| 82 | contracts | [lib.rs:149:5 - 149:50](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/lib.rs) |



## Error Handling



### Unsafe Unwrap

**Impact:** Medium

**Issue:** Unsafe usage of `unwrap`

**Description:** This vulnerability class pertains to the inappropriate usage of the unwrap method in Rust, which is commonly employed for error handling. The unwrap method retrieves the inner value of an Option or Result, but if an error or None occurs, it triggers a panic and crashes the program.    

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/rust/unsafe-unwrap)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 8 | contracts | [lib.rs:418:9 - 418:60](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 9 | contracts | [lib.rs:422:9 - 422:62](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 10 | contracts | [lib.rs:426:9 - 426:64](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 11 | contracts | [lib.rs:430:9 - 430:66](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 18 | contracts | [lib.rs:173:5 - 173:37](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |
| 20 | contracts | [lib.rs:205:28 - 205:62](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |
| 23 | contracts | [lib.rs:427:9 - 427:43](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |
| 26 | adapters | [lib.rs:291:5 - 291:58](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |



## Resource Management



### Dynamic Storage

**Impact:** Medium

**Issue:** Using dynamic types in instance or persistent storage can lead to unnecessary growth or storage-related vulnerabilities.

**Description:** Using dynamic types in instance or persistent storage can lead to unnecessary growth or storage-related vulnerabilities.

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/soroban/dynamic-storage)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 6 | contracts | [lib.rs:330:9 - 330:55](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |



## DoS



### Dos Unexpected Revert With Storage

**Impact:** Medium

**Issue:** This storage (vector or map) operation is called without access control

**Description:**  It occurs by preventing transactions by other users from being successfully executed forcing the blockchain state to revert to its original state.

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/soroban/dos-unexpected-revert-with-storage)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 7 | contracts | [lib.rs:346:16 - 346:25](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 14 | contracts | [lib.rs:465:21 - 465:30](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 21 | contracts | [lib.rs:267:14 - 267:23](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |
| 22 | contracts | [lib.rs:347:20 - 347:23](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |


### Dos Unbounded Operation

**Impact:** Medium

**Issue:** In order to prevent a single transaction from consuming all the gas in a block, unbounded operations must be avoided

**Description:** In order to prevent a single transaction from consuming all the gas in a block, unbounded operations must be avoided. This includes loops that do not have a bounded number of iterations, and recursive calls.    

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/soroban/dos-unbounded-operation)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 13 | contracts | [lib.rs:463:9 - 467:10](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |



## Arithmetic



### Integer Overflow Or Underflow

**Impact:** Critical

**Issue:** Potential for integer arithmetic overflow/underflow. Consider checked, wrapping or saturating arithmetic.

**Description:** An overflow/underflow is typically caught and generates an error. When it is not caught, the operation will result in an inexact result which could lead to serious problems.

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/soroban/integer-overflow-or-underflow)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 3 | contracts | [lib.rs:175:26 - 175:31](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 4 | contracts | [lib.rs:238:5 - 238:57](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 5 | contracts | [lib.rs:302:24 - 302:31](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 12 | contracts | [lib.rs:442:13 - 442:19](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 15 | contracts | [lib.rs:464:49 - 464:58](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/oracle/src/lib.rs) |
| 19 | contracts | [lib.rs:201:5 - 201:43](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |
| 24 | contracts | [lib.rs:448:13 - 448:68](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/allocation-engine/src/lib.rs) |
| 27 | adapters | [lib.rs:304:5 - 304:47](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 28 | adapters | [lib.rs:379:8 - 379:69](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 29 | adapters | [lib.rs:494:17 - 494:76](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 30 | adapters | [lib.rs:498:12 - 498:44](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 31 | adapters | [lib.rs:506:20 - 506:36](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 32 | adapters | [lib.rs:510:31 - 510:77](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 33 | adapters | [lib.rs:517:22 - 517:51](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 34 | adapters | [lib.rs:536:17 - 536:33](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 35 | adapters | [lib.rs:543:37 - 543:73](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 38 | adapters | [lib.rs:561:37 - 561:56](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 39 | adapters | [lib.rs:576:37 - 576:54](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 40 | adapters | [lib.rs:577:33 - 577:64](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 41 | adapters | [lib.rs:594:33 - 594:45](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 42 | adapters | [lib.rs:627:20 - 627:43](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 43 | adapters | [lib.rs:635:40 - 635:73](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 44 | adapters | [lib.rs:645:33 - 645:45](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 45 | adapters | [lib.rs:670:36 - 670:51](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 46 | adapters | [lib.rs:671:33 - 671:45](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 47 | adapters | [lib.rs:726:9 - 726:100](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 55 | contracts | [accounting.rs:42:5 - 42:42](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 56 | contracts | [accounting.rs:91:9 - 91:36](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 57 | contracts | [accounting.rs:102:42 - 102:57](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 58 | contracts | [accounting.rs:102:59 - 102:75](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 59 | contracts | [accounting.rs:112:42 - 112:58](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 60 | contracts | [accounting.rs:112:60 - 112:75](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 61 | contracts | [accounting.rs:124:13 - 124:29](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 62 | contracts | [accounting.rs:125:13 - 125:28](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 63 | contracts | [accounting.rs:131:9 - 131:37](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 64 | contracts | [accounting.rs:160:5 - 160:27](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 65 | contracts | [accounting.rs:189:9 - 189:46](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/accounting.rs) |
| 66 | contracts | [queue.rs:121:32 - 121:38](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 67 | contracts | [queue.rs:122:36 - 122:71](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 68 | contracts | [queue.rs:143:36 - 143:73](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 69 | contracts | [queue.rs:176:13 - 176:22](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 70 | contracts | [queue.rs:180:57 - 180:66](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 71 | contracts | [queue.rs:180:68 - 180:78](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 72 | contracts | [queue.rs:185:9 - 185:27](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 73 | contracts | [queue.rs:186:9 - 186:24](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 74 | contracts | [queue.rs:187:9 - 187:25](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 75 | contracts | [queue.rs:192:40 - 192:77](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 76 | contracts | [queue.rs:193:41 - 193:77](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 77 | contracts | [queue.rs:194:45 - 194:85](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 78 | contracts | [queue.rs:204:9 - 204:18](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |
| 80 | contracts | [queue.rs:217:37 - 217:73](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/contracts/vault/src/queue.rs) |


### Divide Before Multiply

**Impact:** Medium

**Issue:** Division before multiplication might result in a loss of precision

**Description:** Division before multiplication might result in a loss of precision

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/rust/divide-before-multiply)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 36 | adapters | [lib.rs:510:31 - 510:72](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |
| 37 | adapters | [lib.rs:510:31 - 510:67](https://github.com/agamafinance/agama-stellar-vaults/blob/1ff549f4c9b0ee8d94b2a0a99baf2df99a927ad7/adapters/private-credit/src/lib.rs) |


