

<style>
.markdown-body table {min-width: 100%;width: 100%;display: table;}
thead {min-width: 100%;width: 100%;}
th {min-width: 60%;width: 60%;}
th:last-child {min-width: 20%;width: 20%;}
th:first-child {min-width: 20%;width: 20%;}
</style>



# Scout Report - Agama Stellar Vaults - 2026-12-10

## Summary

| <span style="color:green">Crate</span> | <span style="color:green">Status</span> | <span style="color:green">Critical</span> | <span style="color:green">Medium</span> | <span style="color:green">Minor</span> | <span style="color:green">Enhancement</span> | 
| - | - | - | - | - | - | 
| agama_allocation_engine | Analyzed | 0 | 0 | 0 | 0 | 
| agama_etherfuse_adapter | Analyzed | 0 | 0 | 0 | 0 | 
| agama_integration_tests | <span style="color:red">Compilation errors</span> | N/A | N/A | N/A | N/A | 
| agama_interfaces | Analyzed | 0 | 0 | 0 | 0 | 
| agama_oracle | Analyzed | 0 | 0 | 0 | 0 | 
| agama_private_credit_adapter | Analyzed | 0 | 0 | 0 | 0 | 
| agama_vault | Analyzed | 0 | 0 | 0 | 0 | 


Issues found:



- [Soroban Version](#soroban-version) (1 results) (Enhancement)



## Best Practices



### Soroban Version

**Impact:** Enhancement

**Issue:** Use the latest version of Soroban

**Description:** Using a older version of Soroban can be dangerous, as it may have bugs or security issues. Use the latest version available.

[**Learn More**](https://coinfabrik.github.io/scout-audit/docs/detectors/soroban/soroban-version)

#### Findings

| ID  | Package | File Location |
| --- | ------- | ------------- |
| 0 | tests | [lib.rs:1:1 - 1:1](tests/integration/src/lib.rs) |


