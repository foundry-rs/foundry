use super::*;

#[derive(Clone, Copy, Debug)]
pub(crate) enum CallKind {
    Call,
    CallCode,
    DelegateCall,
    StaticCall,
}

/// A part of an account's state that a step uses and that a write through a symbolic address does
/// not show on the accounts the run comes to know later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountPart {
    Code,
    Nonce,
    Storage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CreateKind {
    Create,
    Create2,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StepOutcome {
    Continue,
    Forked,
    Halt,
    Revert,
    ExceptionalHalt,
    Failure,
    AssumeRejected,
    /// A `vm.skip(true)` of the root frame whose revert reached it, as in a `check*` test.
    Skipped,
}

pub(crate) enum CheatcodeOutcome {
    Continue(Vec<SymExpr>),
    ContinueData(SymReturnData),
    Revert(SymReturnData),
    /// A call that may fail or pass: `passing` continues as a successful call, and the current path
    /// fails, reverting with `revert` or, for an assertion, setting the fail slot.
    Fork {
        passing: Box<PathState>,
        revert: Option<SymReturnData>,
    },
    /// A call that returns one of several values: each choice continues on its own path with its
    /// constraints. The list is never empty.
    Choices(Vec<(Vec<SymBoolExpr>, SymReturnData)>),
}
