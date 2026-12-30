# Unused return value

**Severity**: `Med`
**ID**: `unused-return`

## What it does

Detects high-level external calls, including external library calls, that return one or more
values when the entire result is discarded or any slot of a tuple return is omitted.
This includes calls with `gas` or `value` options and `try` calls that omit `returns` or leave
any return value unnamed, as in `returns (uint256 price, bool)`.
ERC20 `transfer` and `transferFrom` are excluded as they are handled by the separate
`erc20-unchecked-transfer` lint. Internal calls, including library calls and
qualified base-contract calls, are excluded.

## Why is this bad?

Discarding a return value can hide an application-level failure or ignore the result of a query.
For example, a call that returns `false` without reverting still enters the success block of a
`try` statement.

## Example

```solidity
interface IOracle {
    function getPrice(address token) external returns (uint256);
}

contract Example {
    IOracle oracle;

    function updatePrice(address token) external {
        oracle.getPrice(token); // return value silently discarded
    }
}
```

Use instead:

```solidity
interface IOracle {
    function getPrice(address token) external returns (uint256);
}

contract Example {
    IOracle oracle;
    uint256 public lastPrice;

    function updatePrice(address token) external {
        lastPrice = oracle.getPrice(token);
    }
}
```
