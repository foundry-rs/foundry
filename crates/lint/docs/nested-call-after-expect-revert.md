# Nested call after `vm.expectRevert`

**Severity**: `Med`
**ID**: `nested-call-after-expect-revert`

## What it does

Flags an external call that is nested in the call following `vm.expectRevert` or
`vm.expectPartialRevert`, for example as an argument, as the receiver, or in the call options.
Contract creations, public library calls, and the `sha256`, `ripemd160`, and `ecrecover`
precompiles count as external calls. Cheatcode calls do not.

## Why is this bad?

These cheatcodes apply to the next call, and Solidity evaluates nested calls before the call that
uses their result. The test therefore checks the nested call instead of the intended one.

If the nested call succeeds, the test fails with `next call did not revert as expected` even though
the outer call would revert. If the nested call reverts, the expectation is met and the outer call
is not checked, so the test can pass although the outer call succeeds.

## Example

```solidity
vm.expectRevert(Vault.InsufficientBalance.selector);
vault.withdraw(vault.maxWithdraw(user) + 1);
```

Use instead:

```solidity
uint256 amount = vault.maxWithdraw(user) + 1;
vm.expectRevert(Vault.InsufficientBalance.selector);
vault.withdraw(amount);
```

## Limitations

Only calls nested in another external call, a cheatcode call or a `console.log` call are flagged.
If `_withdraw` and `_amount` are internal functions, `_withdraw(vault.maxWithdraw(user))` and
`vault.withdraw(_amount())` can have the same problem without a warning.

With a count above 1, as in `vm.expectRevert(Vault.InsufficientBalance.selector, 2)`, the
expectation also applies to the calls after the first one, but only the first one is checked.
