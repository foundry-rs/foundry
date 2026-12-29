use crate::sol::SolLint;

mod assert_state_change;
mod cheatcode_environment;
mod dangerous_unary_operator;
mod div_mul;
mod duplicate_storage_namespace;
mod ecrecover;
mod incorrect_erc20_interface;
mod incorrect_erc721_interface;
mod incorrect_storage_namespace_slot;
mod incorrect_strict_equality;
mod locked_ether;
mod mapping_deletion;
mod nested_call_after_expect_revert;
mod non_reentrant_not_first;
mod tautological_compare;
mod tautology;
mod tx_origin;
mod uninitialized_local;
mod uninitialized_state_variables;
mod unsafe_oz_erc721_mint;
mod unsafe_typecast;
mod unused_return;
mod weak_prng;

register_lints!(
    assert_state_change: (AssertStateChange, late, (ASSERT_STATE_CHANGE));
    cheatcode_environment: (CheatcodeEnvironment, project, (ENVIRONMENT_READ_ACROSS_MUTATION));
    dangerous_unary_operator: (DangerousUnaryOperator, early, (DANGEROUS_UNARY_OPERATOR));
    div_mul: (DivideBeforeMultiply, late, (DIVIDE_BEFORE_MULTIPLY));
    ecrecover: (Ecrecover, late, (ECRECOVER));
    incorrect_erc20_interface: (IncorrectERC20Interface, late, (INCORRECT_ERC20_INTERFACE));
    incorrect_erc721_interface: (IncorrectERC721Interface, late, (INCORRECT_ERC721_INTERFACE));
    incorrect_strict_equality: (IncorrectStrictEquality, late, (INCORRECT_STRICT_EQUALITY));
    tautology: (TypeBasedTautology, late, (TYPE_BASED_TAUTOLOGY));
    tx_origin: (TxOrigin, early, (TX_ORIGIN));
    uninitialized_local: (UninitializedLocal, late, (UNINITIALIZED_LOCAL));
    uninitialized_state_variables:
        (UninitializedStateVariables, late, (UNINITIALIZED_STATE_VARIABLES));
    unsafe_oz_erc721_mint: (UnsafeOzErc721Mint, late, (UNSAFE_OZ_ERC721_MINT));
    unsafe_typecast: (UnsafeTypecast, late, (UNSAFE_TYPECAST));
    unused_return: (UnusedReturn, late, (UNUSED_RETURN));
    locked_ether: (LockedEther, late, (LOCKED_ETHER));
    mapping_deletion: (MappingDeletion, late, (MAPPING_DELETION));
    non_reentrant_not_first: (NonReentrantNotFirst, late, (NON_REENTRANT_NOT_FIRST));
    weak_prng: (WeakPrng, late, (WEAK_PRNG));
    tautological_compare: (TautologicalCompare, late, (TAUTOLOGICAL_COMPARE));
    duplicate_storage_namespace:
        (DuplicateStorageNamespace, late, (DUPLICATE_STORAGE_NAMESPACE));
    incorrect_storage_namespace_slot:
        (IncorrectStorageNamespaceSlot, late, (INCORRECT_STORAGE_NAMESPACE_SLOT));
    nested_call_after_expect_revert:
        (NestedCallAfterExpectRevert, late, (NESTED_CALL_AFTER_EXPECT_REVERT));
);
