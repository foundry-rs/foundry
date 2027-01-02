use forge_fmt::{DocCommentStyle, FormatterConfig};
use foundry_config::fmt::{IndentStyle, IntTypes, MultilineFuncHeaderStyle, SingleLineBlockStyle};
use foundry_test_utils::init_tracing;
use snapbox::{Data, assert_data_eq, str};
use solar::{
    ast::{self, Visit},
    sema::Compiler,
};
use std::{
    fmt::Write,
    fs,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Arc,
};

#[track_caller]
fn format(source: &str, path: &Path, fmt_config: Arc<FormatterConfig>) -> String {
    let mut compiler = Compiler::new(
        solar::interface::Session::builder().with_buffer_emitter(Default::default()).build(),
    );

    match forge_fmt::format_source(source, Some(path), fmt_config, &mut compiler).into_result() {
        Ok(formatted) => formatted,
        Err(e) => panic!("failed to format {path:?}: {e}"),
    }
}

#[track_caller]
fn assert_eof(content: &str) {
    assert!(content.ends_with('\n'), "missing trailing newline");
    assert!(!content.ends_with("\n\n"), "extra trailing newline");
}

#[test]
fn binary_assignment_layout_ignores_operator_spacing() {
    for (line_length, source, expected) in [
        (
            105,
            r#"contract C {
    function f() external {
        p2pSupplyRate =
            p2pSupplyRate.mul(CompoundMath.WAD - shareOfTheDelta) +
            _params.poolRate.mul(shareOfTheDelta);
    }
}
"#,
            r#"contract C {
    function f() external {
        p2pSupplyRate = p2pSupplyRate.mul(CompoundMath.WAD - shareOfTheDelta)
            + _params.poolRate.mul(shareOfTheDelta);
    }
}
"#,
        ),
        (
            116,
            r#"contract C {
    function f() external {
        p2pSupplyGrowthFactor =
            p2pGrowthFactor -
            (_params.reserveFactor * (p2pGrowthFactor - poolSupplyGrowthFactor)) /
            MAX_BASIS_POINTS;
    }
}
"#,
            r#"contract C {
    function f() external {
        p2pSupplyGrowthFactor = p2pGrowthFactor
            - (_params.reserveFactor * (p2pGrowthFactor - poolSupplyGrowthFactor)) / MAX_BASIS_POINTS;
    }
}
"#,
        ),
        (
            120,
            r#"contract C {
    function f() external {
        uint256 poolTVL = (IERC20Detailed(address(_cpToken)).totalSupply() *
            _cpToken.getCurrentExchangeRate()) / 10**18;
    }
}
"#,
            r#"contract C {
    function f() external {
        uint256 poolTVL =
            (IERC20Detailed(address(_cpToken)).totalSupply() * _cpToken.getCurrentExchangeRate()) / 10 ** 18;
    }
}
"#,
        ),
    ] {
        let config = Arc::new(FormatterConfig { line_length, ..Default::default() });
        assert_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn line_end_operators_do_not_change_layout() {
    for (source, expected) in [
        (
            r#"contract C {
    function f() internal view returns (uint256) {
        return
            super._postOpGasBudget(userOp) +
            Math.ternary(_fetchGuarantor(userOp) == address(0), 0, _guaranteedPostOpCost());
    }
}
"#,
            r#"contract C {
    function f() internal view returns (uint256) {
        return super._postOpGasBudget(userOp)
            + Math.ternary(_fetchGuarantor(userOp) == address(0), 0, _guaranteedPostOpCost());
    }
}
"#,
        ),
        (
            r#"contract C {
    function f() internal view returns (uint256) {
        return c
            ? super._postOpGasBudget(userOp) +
                Math.ternary(_fetchGuarantor(userOp) == address(0), 0, _postOpBudget())
            : 0;
    }
}
"#,
            r#"contract C {
    function f() internal view returns (uint256) {
        return c
            ? super._postOpGasBudget(userOp) + Math.ternary(_fetchGuarantor(userOp) == address(0), 0, _postOpBudget())
            : 0;
    }
}
"#,
        ),
    ] {
        let config = Arc::new(FormatterConfig::default());
        assert_eq!(format(source, Path::new("test.sol"), config.clone()), expected);
        assert_eq!(format(expected, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn for_initializer_leading_comment_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        for (
            /* lead
            detail */ uint i = 0; i < 1; ++i
        ) {}
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        for (
            /* lead
            detail */
            uint256 i = 0;
            i < 1;
            ++i
        ) {}
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn for_initializer_comment_run_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        for (uint i = 0 /* detail
        more */; // after init
        i < 1; ++i) {}
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        for (
            uint256 i = 0;

            /* detail
            more */
            // after init
            i < 1;
            ++i
        ) {}
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn for_keyword_comment_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        for // comment
        (; ; ++i) {}
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        for // comment
            (;; ++i) {}
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn block_opening_comment_run_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        if (a) {} else { // First.
            // Second.
            f();
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        if (a) {} else {
            // First.
            // Second.
            f();
        }
    }
}
"#;
    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig { wrap_comments, ..Default::default() });
        assert_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn chained_named_call_layout_ignores_source_spacing() {
    let path = Path::new("test.sol");

    for (line_length, bracket_spacing, compact, spaced) in [
        (
            40,
            false,
            "factory().foo(a,b,c).baz({value: result});",
            "factory().foo(a, b, c).baz({value: result});",
        ),
        (
            32,
            false,
            "factory().foo(a+b).baz({value: result});",
            "factory().foo(a + b).baz({value: result});",
        ),
        (
            34,
            false,
            "factory().foo([a,b]).baz({value: result});",
            "factory().foo([a, b]).baz({value: result});",
        ),
        (38, true, "factory().foo(a,b,c).baz({});", "factory().foo(a, b, c).baz({ });"),
    ] {
        let config =
            Arc::new(FormatterConfig { line_length, bracket_spacing, ..Default::default() });
        let source = |expr| format!("contract C {{ function f() external {{ {expr} }} }}");
        assert_eq!(
            format(&source(compact), path, config.clone()),
            format(&source(spaced), path, config),
        );
    }
}

#[test]
fn statement_trailing_blank_line_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        uint value;
        value += 1
        /* detail. */

        ;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        uint256 value;
        value += 1;
        /* detail. */
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn source_offsets_with_unicode_and_crlf() {
    let source = r#"// 😀 文
contract C {
    /// First line.
    /// Second line.
    function f() external {
        // forgefmt: disable-next-line
        uint  x =  1; // Comment.
    }
}
"#
    .replace('\n', "\r\n");
    let path = Path::new("offset.sol");
    let mut compiler = Compiler::new(
        solar::interface::Session::builder().with_buffer_emitter(Default::default()).build(),
    );
    forge_fmt::format_source(
        "// Different file with Unicode: 😀\ncontract Prefix {}",
        Some(Path::new("prefix.sol")),
        Arc::new(FormatterConfig::default()),
        &mut compiler,
    )
    .into_result()
    .unwrap();

    for config in [
        FormatterConfig::default(),
        FormatterConfig {
            wrap_comments: true,
            docs_style: DocCommentStyle::Block,
            ..Default::default()
        },
    ] {
        let config = Arc::new(config);
        let expected = format(&source, path, config.clone());
        let actual = forge_fmt::format_source(&source, Some(path), config, &mut compiler)
            .into_result()
            .unwrap();
        assert_eq!(actual, expected);
    }
}

// <https://github.com/foundry-rs/foundry/issues/3831>
#[test]
fn disable_line_uses_comment_context() {
    let source = r#"contract  C {
    function f() public {
        // forgefmt: disable-line
        assembly { sstore(   0, 0)
            sstore(1,    1)
        }

        assembly { sstore(   2, 2) } // forgefmt: disable-line
    }
}
"#;
    let expected = r#"contract C {
    function f() public {
        // forgefmt: disable-line
        assembly { sstore(   0, 0)
            sstore(1,    1)
        }
        assembly { sstore(   2, 2) } // forgefmt: disable-line
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn disabled_line_inside_statement_prints_keywords_once() {
    // Each directive covers only part of a statement, so the statement is printed while its
    // disabled line is copied verbatim. The copy must not repeat a keyword or operator that the
    // printer already printed.
    let source = r#"contract C {
    function f(uint256 kind) internal returns (uint256) {
        if (kind == 1) a();
        else if (kind == 2) b(alpha00000001, alpha00000002, alpha00000003,     alpha00000004, alpha00000005, alpha00000006); // forgefmt: disable-line
        if (kind == 3) a();
        else b(alpha00000001, alpha00000002, alpha00000003,     alpha00000004, alpha00000005, alpha00000006); // forgefmt: disable-line
        // forgefmt: disable-next-line
        emit   Transfer(alpha00000001,     alpha00000002);
        // forgefmt: disable-next-line
        total = gasInstructionCount        * GAS_INSTRUCTION_SIZE
            + gasDropOffInstructionCount * GAS_DROP_OFF_INSTRUCTION_SIZE;
        reallyLongStorageVariableName.someNestedStructField.anotherField.finalValue =
            Defaults.MAXIMUM_FEE_BASIS_POINTS; // forgefmt: disable-line
        unchecked {
            // forgefmt: disable-next-line
            return gasInstructionCount        * GAS_INSTRUCTION_SIZE
                + gasDropOffInstructionCount * GAS_DROP_OFF_INSTRUCTION_SIZE;
        }
    }
}
"#;
    let expected = r#"contract C {
    function f(uint256 kind) internal returns (uint256) {
        if (kind == 1) a();
        else if (kind == 2) b(alpha00000001, alpha00000002, alpha00000003,     alpha00000004, alpha00000005, alpha00000006); // forgefmt: disable-line
        if (kind == 3) a();
        else b(alpha00000001, alpha00000002, alpha00000003,     alpha00000004, alpha00000005, alpha00000006); // forgefmt: disable-line
        // forgefmt: disable-next-line
        emit   Transfer(alpha00000001,     alpha00000002);
        // forgefmt: disable-next-line
        total = gasInstructionCount        * GAS_INSTRUCTION_SIZE
            + gasDropOffInstructionCount * GAS_DROP_OFF_INSTRUCTION_SIZE;
        reallyLongStorageVariableName.someNestedStructField.anotherField.finalValue = Defaults.MAXIMUM_FEE_BASIS_POINTS; // forgefmt: disable-line
        unchecked {
            // forgefmt: disable-next-line
            return gasInstructionCount        * GAS_INSTRUCTION_SIZE
                + gasDropOffInstructionCount * GAS_DROP_OFF_INSTRUCTION_SIZE;
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config.clone()), expected);
    // A disabled line starts after the `\n` of a CRLF line break.
    let formatted = format(&source.replace('\n', "\r\n"), path, config);
    assert_eq!(formatted.replace("\r\n", "\n"), expected);
}

#[test]
fn disabled_line_after_split_keyword_keeps_code() {
    // The keyword ends a line and the disabled line after it is copied verbatim. The copy must not
    // drop the start of that line, join it to the keyword, or put it inside a comment.
    let source = r#"contract C {
    function f(uint256 kind) internal {
        if (kind == 1) {
            a();
        } else
            if (kind == 2)   b(); // forgefmt: disable-line
        unchecked // forgefmt: disable-line
        {   total = kind   * 2; } // forgefmt: disable-line
        unchecked // comment
        {   total = kind   * 2; // forgefmt: disable-line
            total   += 1;
        }
        // forgefmt: disable-next-line
        foo = new
            Foo(kind,   total); // forgefmt: disable-line
        // forgefmt: disable-next-line
        delete
            values[  kind]; // forgefmt: disable-line
    }
}
"#;
    let expected = r#"contract C {
    function f(uint256 kind) internal {
        if (kind == 1) {
            a();
        } else
            if (kind == 2)   b(); // forgefmt: disable-line
        unchecked // forgefmt: disable-line
        {   total = kind   * 2; } // forgefmt: disable-line
        unchecked // comment
        {   total = kind   * 2; // forgefmt: disable-line
            total += 1;
        }
        // forgefmt: disable-next-line
        foo = new
            Foo(kind,   total); // forgefmt: disable-line
        // forgefmt: disable-next-line
        delete
            values[  kind]; // forgefmt: disable-line
    }
}
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config.clone()), expected);
    let formatted = format(&source.replace('\n', "\r\n"), path, config);
    assert_eq!(formatted.replace("\r\n", "\n"), expected);
}

#[test]
fn disabled_line_after_condition_or_header_keeps_code() {
    // A directive disables a part of a statement head or of a function header. The head is copied
    // as a whole then, so the copy must not drop or repeat the code and comments around that part.
    let source = r#"interface I {
    function get(address self) external view
        returns (  uint256); // forgefmt: disable-line
    function find(address self) // forgefmt: disable-line
        returns (  uint256); // forgefmt: disable-line
    function count(address self) external returns
        // forgefmt: disable-next-line
        (  uint256);
    function set(address self) external returns
        (  uint256); // forgefmt: disable-line
    function list(address self) external returns // comment
        ( // forgefmt: disable-line
        uint256 a, uint256 b);
}

contract C {
    function g(uint256 kind)
        only(  kind) {} // forgefmt: disable-line

    function g(bool self) public
        returns (  uint256) // forgefmt: disable-line
        /* comment */ {
        a();
    }

    function g(bytes32 self) public
        returns (  uint256) // forgefmt: disable-line
        /* one */ /* two */ {
        a();
    }

    function g(address self)
        returns (  uint256) // forgefmt: disable-line
    {
        a();
    }

    function g(int256 self) // forgefmt: disable-line
        returns (  uint256) // forgefmt: disable-line
    { // forgefmt: disable-line
        a();
    }

    function f(uint256 kind) public pure
        only(  kind) // forgefmt: disable-line
        returns (uint256)
    { // forgefmt: disable-line
        if
            (kind == 1)   a(); // forgefmt: disable-line
        if // comment
        (kind == 2)   a(); // forgefmt: disable-line
        if (kind == 3)
        { // forgefmt: disable-line
            a();
        }
        while
            (  kind > 4) { // forgefmt: disable-line
            a();
        }
        if // comment
            (kind == 2)   a(); // forgefmt: disable-line
        while (kind == 3)
            {   a(); } // forgefmt: disable-line
        do {
            a();
        } while
            (  kind > 5); // forgefmt: disable-line
        for (uint256 i; i < 1; i++)
            {   a(); // forgefmt: disable-line
        }
        for (uint256 i = 0; // comment
            i < 10; ++i)
            { // forgefmt: disable-line
            a();
        }
        for (uint256 i;   i < 1; i++) { // forgefmt: disable-line
            a();
        }
        if (kind == 4) {
            a();
        } else
            { // forgefmt: disable-line
            a();
        }
        (uint256 x, uint256 y) =
            two(  kind); // forgefmt: disable-line
        // forgefmt: disable-next-line
        (uint256 v,   uint256 w) =
            two(kind);
        unchecked
            /* comment */ {   x = y   * 2; // forgefmt: disable-line
        }
    }
}
"#;
    let expected = r#"interface I {
    function get(address self) external view
        returns (  uint256); // forgefmt: disable-line
    function find(address self) // forgefmt: disable-line
        returns (  uint256); // forgefmt: disable-line
    function count(address self) external returns
        // forgefmt: disable-next-line
        (  uint256);
    function set(address self) external returns
        (  uint256); // forgefmt: disable-line
    function list(address self) external returns // comment
        ( // forgefmt: disable-line
        uint256 a, uint256 b);
}

contract C {
    function g(uint256 kind)
        only(  kind) {} // forgefmt: disable-line

    function g(bool self) public
        returns (  uint256) // forgefmt: disable-line
        /* comment */ {
        a();
    }

    function g(bytes32 self) public
        returns (  uint256) // forgefmt: disable-line
        /* one */ /* two */ {
        a();
    }

    function g(address self)
        returns (  uint256) // forgefmt: disable-line
    {
        a();
    }

    function g(int256 self) // forgefmt: disable-line
        returns (  uint256) // forgefmt: disable-line
    { // forgefmt: disable-line
        a();
    }

    function f(uint256 kind) public pure
        only(  kind) // forgefmt: disable-line
        returns (uint256)
    { // forgefmt: disable-line
        if
            (kind == 1)   a(); // forgefmt: disable-line
        if // comment
        (kind == 2)   a(); // forgefmt: disable-line
        if (kind == 3)
        { // forgefmt: disable-line
            a();
        }
        while
            (  kind > 4) { // forgefmt: disable-line
            a();
        }
        if // comment
            (kind == 2)   a(); // forgefmt: disable-line
        while (kind == 3)
            {   a(); } // forgefmt: disable-line
        do {
            a();
        } while
            (  kind > 5); // forgefmt: disable-line
        for (uint256 i; i < 1; i++)
            {   a(); // forgefmt: disable-line
        }
        for (uint256 i = 0; // comment
            i < 10; ++i)
            { // forgefmt: disable-line
            a();
        }
        for (uint256 i;   i < 1; i++) { // forgefmt: disable-line
            a();
        }
        if (kind == 4) {
            a();
        } else
            { // forgefmt: disable-line
            a();
        }
        (uint256 x, uint256 y) =
            two(  kind); // forgefmt: disable-line
        // forgefmt: disable-next-line
        (uint256 v,   uint256 w) =
            two(kind);
        unchecked
            /* comment */ {   x = y   * 2; // forgefmt: disable-line
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config.clone()), expected);
    let formatted = format(&source.replace('\n', "\r\n"), path, config);
    assert_eq!(formatted.replace("\r\n", "\n"), expected);
}

#[test]
fn disabled_block_before_body_is_idempotent() {
    // A disabled block starts or ends between a head and the disabled line of its brace.
    let source = r#"contract C {
    // forgefmt: disable-start
    function g()   returns   (uint256 r)
    // forgefmt: disable-end
    {   r = 1;   } // forgefmt: disable-line

    function f(bool a) public {
        while (a) // forgefmt: disable-start
        { // forgefmt: disable-line
            x(  1);
            // forgefmt: disable-end
        }
        if (a) // forgefmt: disable-start
        { // forgefmt: disable-line
            x(  1);
            // forgefmt: disable-end
        }
        for (uint256 i; i < 1; i++) // forgefmt: disable-start
        { // forgefmt: disable-line
            x(  1);
            // forgefmt: disable-end
        }
    }
}
"#;
    let expected = r#"contract C {
    // forgefmt: disable-start
    function g()   returns   (uint256 r)
    // forgefmt: disable-end
    {   r = 1;   } // forgefmt: disable-line

    function f(bool a) public {
        while (a) // forgefmt: disable-start
        { // forgefmt: disable-line
            x(  1);
            // forgefmt: disable-end
        }
        if (a) // forgefmt: disable-start
        { // forgefmt: disable-line
            x(  1);
            // forgefmt: disable-end
        }
        for (uint256 i; i < 1; i++) // forgefmt: disable-start
        { // forgefmt: disable-line
            x(  1);
            // forgefmt: disable-end
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config), expected);
}

#[test]
fn disabled_end_of_split_head_keeps_spacing() {
    let source = r#"contract C {
    function f(uint256 a) public {
        for (uint256 i; i < 1;
            i++)   {   x(  1); } // forgefmt: disable-line
        while (a ==
            1)   {   x(  1); } // forgefmt: disable-line
        if (a ==
            1)   {   x(  1); } // forgefmt: disable-line
    }
}
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    let expected = r#"contract C {
    function f(uint256 a) public {
        for (uint256 i; i < 1;
            i++)   {   x(  1); } // forgefmt: disable-line
        while (a ==
            1)   {   x(  1); } // forgefmt: disable-line
        if (a ==
            1)   {   x(  1); } // forgefmt: disable-line
    }
}
"#;
    assert_eq!(format(source, path, config.clone()), expected);
    let formatted = format(&source.replace('\n', "\r\n"), path, config);
    assert_eq!(formatted.replace("\r\n", "\n"), expected);
}

#[test]
fn disabled_brace_after_comment_keeps_spacing() {
    // A comment before a disabled brace stays there, instead of moving into the parentheses of the
    // condition or before `else`.
    let source = r#"contract C {
    function f(uint256 k) public {
        while (k > 0) // z
        { // forgefmt: disable-line
            x(  1);
        }
        if (k > 0) {
            x(  1);
        } else // z
        { // forgefmt: disable-line
            x(  1);
        }
        if (k > 1) {
            x(  1);
        } /* z */ else
        {   x(  1); // forgefmt: disable-line
            x(  2);
        }
        if (k > 2) {
            x(  1);
        } /* y */ /* z */ else {   x(  1);   } // forgefmt: disable-line
    }
}
"#;
    let expected = r#"contract C {
    function f(uint256 k) public {
        while (k > 0) // z
        { // forgefmt: disable-line
            x(1);
        }
        if (k > 0) {
            x(1);
        } else // z
        { // forgefmt: disable-line
            x(1);
        }
        if (k > 1) {
            x(1);
        } /* z */ else
        {   x(  1); // forgefmt: disable-line
            x(2);
        }
        if (k > 2) {
            x(1);
        } /* y */ /* z */ else {   x(  1);   } // forgefmt: disable-line
    }
}
"#;
    let config = Arc::new(FormatterConfig { line_length: 40, ..Default::default() });
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config), expected);
}

#[test]
fn comment_between_disabled_head_and_body_is_idempotent() {
    // Whether the condition fits must not depend on the comment that is copied with it.
    let source = r#"contract C {
    function f() public {
        // forgefmt: disable-next-line
        if (foo(aaaaaaa, bbbbbbbbb))
        // c
        { x(  1); }
        // forgefmt: disable-next-line
        while (foo(aaaaaaa, bbbbbbbbb))
        // c
        { x(  1); }
        // forgefmt: disable-next-line
        while (foo(aaaaaaa, bbbbbbbbb))
        /* c */ { x(  1); }
        while (foo(aaaaaaa, bbbbbbbbb)) /* c */
        { // forgefmt: disable-line
            x(  1);
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() public {
        // forgefmt: disable-next-line
        if (foo(aaaaaaa, bbbbbbbbb))
        // c
        {
            x(1);
        }
        // forgefmt: disable-next-line
        while (foo(aaaaaaa, bbbbbbbbb))
        // c
        {
            x(1);
        }
        // forgefmt: disable-next-line
        while (foo(aaaaaaa, bbbbbbbbb))
        /* c */ {
            x(1);
        }
        while (foo(aaaaaaa, bbbbbbbbb)) /* c */
        { // forgefmt: disable-line
            x(1);
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig { line_length: 48, ..Default::default() });
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config), expected);
}

#[test]
fn disabled_line_in_statement_keeps_all_code() {
    // Disable each line of each statement in turn. Apart from braces and whitespace, the output
    // must have the same code, and each comment once.
    let statements = [
        "if (a == // z\n1) // y\n{ x(  1);\nx(  2); }",
        "if (a ==\n1) // y\nx(  1);\nelse // z\nx(  2);",
        "if (b) { x(  1); } else // z\nif (a ==\n1) {}\nelse\n{ x(  2);\n}",
        "while (foo(aaaaaaa,\nbbbbbbbbb)) // z\n{ x(  1);\nx(  2); }",
        "while (b) a\n= 1;",
        "for (uint256 i; i < 1;\ni++) // z\n{ x(  1);\nx(  2); }",
        "for (;;)\nif (a ==\n1) {}",
        "do {\nx(  1);\n}\nwhile (a == // z\n1);",
        "unchecked // z\n{ x(  1);\nx(  2); }",
        "(uint256 p,\nuint256   q) =\ntwo(  1);",
        "try c.d() {\nx(  1);\n} catch {\nif (b) {\nx(  1);\n}\n}",
        "uint256 p = 1;\nuint256\nq\n= x(  1);",
        "assembly {\nif a {\nlet p := 1 // z\n}\n}",
        "do x(  1);\nwhile (b);",
        "do x(  1); // z\nwhile (b);",
        "if (b) x(  1); else\nx(  2);",
        "if (b)\nx(  1);\n// z\nelse\nx(  2);",
        "if (a ==\n1)\nif (foo(aaaaaaa, bbbbbbbbb, ccccccccc)) { x(  1); } else { x(  2); }",
        "if (b) {\nif (b) {\nx(  1);\n}\n} while (b) {\nx(  2);\n}",
        "if (b) {\nx(  1);\n} if (b) x(  2);\nelse x(  3);",
        "try c.d() {\nx(  1);\n} catch {} x(  2);",
        "{\nx(  1);\n} uint256   p  =\n2;",
    ];
    let path = Path::new("test.sol");
    let code_and_comments = |s: &str| {
        let (mut code, mut comments) = (String::new(), Vec::new());
        for line in s.lines() {
            let (before, comment) = line.split_once("//").unwrap_or((line, ""));
            code.extend(before.chars().filter(|c| !c.is_whitespace() && !matches!(c, '{' | '}')));
            comments.extend((!comment.is_empty()).then(|| comment.trim().to_string()));
        }
        comments.sort();
        (code, comments)
    };
    for statement in statements {
        for (disabled, is_next_line) in
            (0..statement.lines().count()).flat_map(|i| [(i, false), (i, true)])
        {
            for (line_length, wrap_comments, newline) in
                [(120, false, "\n"), (40, false, "\r\n"), (40, true, "\n"), (120, true, "\r\n")]
            {
                let mut source =
                    String::from("contract C {\nfunction f(uint256 a, bool b) public {\n");
                for (i, line) in statement.lines().enumerate() {
                    let is_disabled = i == disabled;
                    // A comment before `=` is dropped.
                    let is_next_line =
                        line.contains("//") || (is_next_line && !line.starts_with('='));
                    if is_disabled && is_next_line {
                        source.push_str("// forgefmt: disable-next-line\n");
                    }
                    source.push_str(line);
                    if is_disabled && !is_next_line {
                        source.push_str(" // forgefmt: disable-line");
                    }
                    source.push('\n');
                }
                source.push_str("y(  3);\n}\n}\n");
                let source = source.replace('\n', newline);
                let config =
                    Arc::new(FormatterConfig { line_length, wrap_comments, ..Default::default() });
                let formatted = format(&source, path, config.clone());
                assert_eq!(
                    code_and_comments(&formatted),
                    code_and_comments(&source),
                    "{source}\n{formatted}"
                );
                assert_eq!(format(&formatted, path, config), formatted, "{source}");
            }
        }
    }
}

#[test]
fn disabled_statement_stays_as_written() {
    // A statement that has a body without braces is copied as a whole. A copied statement stays on
    // the disabled line that it starts on.
    let source = r#"contract C {
    function f(uint256 a, bool b) public {
        do x(  1); // forgefmt: disable-line
        while (a > 0);
        if (b) x(  1); else // forgefmt: disable-line
            x(  2);
        if (b)
            x(  1); // forgefmt: disable-line
        // c
        else x(  2); // forgefmt: disable-line
        if (b) {
            if (a == 1) {
                x(1);
            }
        } while (a  > 0) { // forgefmt: disable-line
            x(2);
        }
        try c.d() {
            x(1);
        } catch   {} x(  2); // forgefmt: disable-line
        uint256 z  = // forgefmt: disable-line
            2;
    }
}
"#;
    let path = Path::new("test.sol");
    for newline in ["\n", "\r\n"] {
        let formatted =
            format(&source.replace('\n', newline), path, Arc::new(FormatterConfig::default()));
        // Copied source keeps its line endings.
        assert_eq!(formatted.replace('\r', ""), source);
    }
}

#[test]
fn disabled_brace_and_statement_keep_closing_brace() {
    // The copies are wider than a line, so they are printed directly. The closing brace must not
    // end up in the comment.
    let source = r#"contract C {
    function f(bool b) public {
        if (b) {} /* c */
        else
        { // forgefmt: disable-line
            x(  3); // forgefmt: disable-line
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig { line_length: 32, ..Default::default() });
    assert_eq!(format(source, Path::new("test.sol"), config), source);
}

#[test]
fn disabled_constant_and_assembly_braces_are_printed_once() {
    let source = r#"contract C {
    uint256 internal constant A = 1;
    uint256 internal
        constant B =   A; // forgefmt: disable-line

    function f() public {
        assembly {
            if a { // forgefmt: disable-line
                mstore(0x40, 1)
            }
            mstore(0x40, 1) // z
        } // forgefmt: disable-line
    }
}
"#;
    for newline in ["\n", "\r\n"] {
        let config = Arc::new(FormatterConfig::default());
        let formatted = format(&source.replace('\n', newline), Path::new("test.sol"), config);
        assert_eq!(formatted.replace('\r', ""), source);
    }
}

#[test]
fn disabled_line_before_modifier_without_parentheses_keeps_code() {
    // Such a modifier has no parameter span, so a copy of its header starts after the name.
    let source = r#"abstract contract C {
    uint256   a; // forgefmt: disable-line

    modifier m {
        _;
    }

    modifier n
        virtual   override { // forgefmt: disable-line
        _;
    }

    modifier o
        virtual  ; // forgefmt: disable-line
}
"#;
    let expected = r#"abstract contract C {
    uint256   a; // forgefmt: disable-line

    modifier m() {
        _;
    }

    modifier n()
        virtual   override { // forgefmt: disable-line
        _;
    }

    modifier o()
        virtual  ; // forgefmt: disable-line
}
"#;
    let path = Path::new("test.sol");
    for newline in ["\n", "\r\n"] {
        let config = Arc::new(FormatterConfig::default());
        let formatted = format(&source.replace('\n', newline), path, config.clone());
        assert_eq!(formatted, expected);
        assert_eq!(format(&formatted, path, config), expected);
    }
}

#[test]
fn disabled_line_inside_list_or_block_stays_as_written() {
    // Apart from the disabled lines, the source is already formatted.
    let source = r#"contract C {
    function f(uint256 a) public returns (uint256) {
        x(  a); // forgefmt: disable-line
        b = a == 1
            // forgefmt: disable-next-line
            || a == 2   || a == 3 || a == 4
            || a == 5;
        x(y(a,
            1,   2), 3); // forgefmt: disable-line
        x([a, 1],
            2,   3); // forgefmt: disable-line
        if (a == 1) {
        // forgefmt: disable-start
        }
        // forgefmt: disable-end
        else { a++; } // forgefmt: disable-line
        do {
            a++;
        } while (a   == 2); // forgefmt: disable-line
        // forgefmt: disable-next-line
        unchecked   {
            { // forgefmt: disable-line
                a++;
            }
        }
        if (a == 2) { // forgefmt: disable-line
            {   a++; // forgefmt: disable-line
            }
        }
    }
}
"#;
    // A directive on a line of its own is copied with the line break after it.
    let crlf = source
        .replace("disable-next-line\n", "disable-next-line\r\n")
        .replace("disable-start\n", "disable-start\r\n");
    let path = Path::new("test.sol");
    for line_length in [60, 80, 120] {
        let config = Arc::new(FormatterConfig { line_length, ..Default::default() });
        assert_eq!(format(source, path, config.clone()), source);
        assert_eq!(format(&source.replace('\n', "\r\n"), path, config.clone()), crlf);
        assert_eq!(format(&crlf, path, config), crlf);
    }
}

#[test]
fn whitespace_before_disabled_line_does_not_change_layout() {
    let source = |spaces: &str, newline: &str| {
        format!(
            "contract C {{
    address constant WETH_TOKEN_ADDR ={spaces}
        0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2; // forgefmt: disable-line
}}
"
        )
        .replace('\n', newline)
    };
    let config = Arc::new(FormatterConfig { line_length: 80, ..Default::default() });
    let path = Path::new("test.sol");
    for newline in ["\n", "\r\n"] {
        for spaces in ["", " ", "\t", "  "] {
            let formatted = format(&source(spaces, newline), path, config.clone());
            assert_eq!(formatted, source("", "\n"));
        }
    }
}

#[test]
fn narrow_multiline_comment_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        for (uint i = 0; i < 10; ++i) /* detail.
        more text. */ {}
    }
}
"#;
    let expected = "contract C {\n    function f() external {\n        for (uint256 i = 0; i < 10; ++i) \n        /* detail.\n        more text. */\n        {}\n    }\n}\n";
    let config = Arc::new(FormatterConfig { line_length: 40, ..Default::default() });

    let first = format(source, Path::new("test.sol"), config.clone());
    assert_eq!(first, expected);
    assert_eq!(format(&first, Path::new("test.sol"), config), first);
}

#[test]
fn wrapped_mixed_comment_at_line_start_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        /* detail.
        more text. */ uint value;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        /* detail.
        more text. */
        uint256 value;
    }
}
"#;
    let config = Arc::new(FormatterConfig { wrap_comments: true, ..Default::default() });

    let first = format(source, Path::new("test.sol"), config.clone());
    assert_eq!(first, expected);
    assert_eq!(format(&first, Path::new("test.sol"), config), first);
}

#[test]
fn wrapped_mixed_comment_stays_glued_to_binary_rhs() {
    let source = r#"contract C {
    function f(uint256 x, uint256 y) external {
        x += /* m1 */ h(x, // m2
            y);
    }
}
"#;
    let expected = r#"contract C {
    function f(uint256 x, uint256 y) external {
        x += /* m1 */ h(
            x, // m2
            y
        );
    }
}
"#;
    let config = Arc::new(FormatterConfig { wrap_comments: true, ..Default::default() });

    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn docs_line_keeps_inline_doc_comments_beside_code() {
    let source = r#"contract C {
    function f(uint256 a) external {
        while (a > 0) /** loop */ a--;
        if (a > 2) /** threshold */ { a++; }
        a += /** amount */ // explanation
            a;
        this.f{value: 1}(
            /** doc */   
            a, b);
        uint256 /**
                 * local note
                 * second line
                 */ // name follows
            y = a;
        if (a > 2) { /** a */ /* b */ a++; }
        if (a > 2) {
            /** */
            /* b */ a++;
        }
        a += /**
 * one
 * two
 */ // c
            a;
        g(a, /** a */ /* b */ /* c */ a);
        assembly { /** */ let y := a }
        unchecked { /* p */ /**
     * doc
     * two
     */ // q
            a++;
        }
        unchecked { /* p */ /* r */ /**
     * doc
     * two
     */ // q
            a++;
        }
    }
}
"#;
    let expected = r#"contract C {
    function f(uint256 a) external {
        while (
            a > 0 /** loop */
        ) {
            a--;
        }
        if (
            a > 2 /** threshold */
        ) {
            a++;
        }
        a /** amount */ // explanation
            += a;
        this.f{value: 1}( /** doc */
            a, b
        );
        uint256
            /// local note
            /// second line
            // name follows
            y = a;
        if (a > 2) {
            /// a
            /* b */
            a++;
        }
        if (a > 2) {
            /* b */
            a++;
        }
        a +=
            /// one
            /// two
            // c
            a;
        g(
            a,
            /// a
            /* b */ /* c */
            a
        );
        assembly { let y := a }
        unchecked { /* p */
            /// doc
            /// two
            // q
            a++;
        }
        unchecked {/* p */ /* r */
            /// doc
            /// two
            // q
            a++;
        }
    }
}
"#;
    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig {
            docs_style: DocCommentStyle::Line,
            wrap_comments,
            ..Default::default()
        });
        assert_eq!(format(source, Path::new("test.sol"), config.clone()), expected);
        assert_eq!(format(expected, Path::new("test.sol"), config), expected);
    }

    // Wrapping splits a run of plain comments, so this one is checked without it.
    let source = "contract C { function f(uint256 a) external { if (a > 2) { /** a */ /* b */ /* c */ a++; } } }";
    let expected = r#"contract C {
    function f(uint256 a) external {
        if (a > 2) {
            /// a
            /* b */ /* c */a++;
        }
    }
}
"#;
    let config =
        Arc::new(FormatterConfig { docs_style: DocCommentStyle::Line, ..Default::default() });
    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn trailing_line_comment_separates_following_comment() {
    let source = r#"contract C {
    function f() external {
        uint value;
        value // Trailing line.
        ; /* Following block.
        more text. */
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        uint256 value;
        value; // Trailing line.
        /* Following block.
        more text. */
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn tab_style_preserves_crlf_disabled_block_lines() {
    let source = "contract C {\n// forgefmt: disable-start\nfunction  disabled( ) external { uint   value = 1; }\n// forgefmt: disable-end\nuint value;\n}\n"
        .replace('\n', "\r\n");
    let expected = "contract C {\n\t// forgefmt: disable-start\nfunction  disabled( ) external { uint   value = 1; }\n// forgefmt: disable-end\n\tuint256 value;\n}\n";
    let config = Arc::new(FormatterConfig { style: IndentStyle::Tab, ..Default::default() });

    assert_eq!(format(&source, Path::new("test.sol"), config), expected);
}

#[test]
fn array_type_comment_before_bracket_is_idempotent() {
    let source = r#"contract C {
    function f() external {
        uint256 /* first */ [
            /* second */

            3
        ] memory values;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        uint256 /* first */ [
            /* second */

            3] memory values;
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn yul_if_width_uses_printed_spacing() {
    let expected = r#"contract C {
    function g() external {
        assembly {
            if eq(x, 1) {
                mstore(0, add(x, 1))
            }
        }
    }
}
"#;
    let inline = r#"contract C {
    function g() external {
        assembly {
            if eq(x, 1) { mstore(0, add(x, 1)) }
        }
    }
}
"#;
    for stmt in ["if eq(x,1) { mstore(0, add(x, 1)) }", "if eq(x, 1) { mstore(0,add(x,1)) }"] {
        let source = format!("contract C {{ function g() external {{ assembly {{ {stmt} }} }} }}");
        for (line_length, output) in [(46, expected), (47, expected), (48, inline)] {
            let config = Arc::new(FormatterConfig { line_length, ..Default::default() });
            let path = Path::new("test.sol");
            assert_eq!(format(&source, path, config.clone()), output);
            assert_eq!(format(output, path, config), output);
        }
    }
}

#[test]
fn yul_assignment_comment_is_idempotent() {
    let source = r#"contract C {
    function f() external pure returns (uint256 x) {
        assembly {
            x := /* comment */ add(1, 2)
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external pure returns (uint256 x) {
        assembly {
            x := /* comment */
            add(1, 2)
        }
    }
}
"#;

    assert_eq!(
        format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn return_expression_comment_is_idempotent() {
    let source = r#"contract C {
    function f() external pure returns (uint256, uint256, bool) {
        return /* return values */ (1234567890, 9876543210, false);
    }
}
"#;
    let expected = r#"contract C {
    function f()
        external
        pure
        returns (uint256, uint256, bool)
    {
        return /* return values */
            (1234567890, 9876543210, false);
    }
}
"#;
    let config =
        Arc::new(FormatterConfig { line_length: 60, wrap_comments: true, ..Default::default() });

    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn unmatched_disable_end_preserves_comments_and_nested_blocks() {
    let source = r#"// forgefmt: disable-end
// forgefmt: disable-end
/**@notice Before disabled blocks.*/
contract  Before {}
// forgefmt: disable-start
contract  OuterDisabled {}
// forgefmt: disable-start
contract  InnerDisabled {}
// forgefmt: disable-end
contract  StillDisabled {}
// forgefmt: disable-end
// forgefmt: disable-end
/* Another comment. */
/**
 * @notice After disabled blocks.
 */
contract  After {}
"#;

    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig { wrap_comments, ..Default::default() });
        assert_data_eq!(
            format(source, Path::new("test.sol"), config),
            str![[r#"
// forgefmt: disable-end
// forgefmt: disable-end
/**
 * @notice Before disabled blocks.
 */
contract Before {}

// forgefmt: disable-start
contract  OuterDisabled {}
// forgefmt: disable-start
contract  InnerDisabled {}
// forgefmt: disable-end
contract  StillDisabled {}
// forgefmt: disable-end
// forgefmt: disable-end
/* Another comment. */
/**
 * @notice After disabled blocks.
 */
contract After {}

"#]]
        );
    }
}

#[test]
fn disable_directive_whitespace_preserves_doc_comments() {
    for start_space in ["", " ", "  ", "\t"] {
        for end_space in ["", " ", "  ", "\t"] {
            let source = format!(
                "// forgefmt:{start_space}disable-start\ncontract  A {{}}\n// forgefmt:{end_space}disable-end\n/**@notice format me*/\ncontract  B {{}}\n"
            );
            let expected = format!(
                "// forgefmt:{start_space}disable-start\ncontract  A {{}}\n// forgefmt:{end_space}disable-end\n/**\n * @notice format me\n */\ncontract B {{}}\n"
            );

            for wrap_comments in [false, true] {
                let config = Arc::new(FormatterConfig { wrap_comments, ..Default::default() });
                assert_data_eq!(format(&source, Path::new("test.sol"), config), expected.clone());
            }
        }
    }
}

#[test]
fn block_disable_directives_preserve_doc_comments() {
    for disabled in [
        "// forgefmt: disable-start\ncontract  A {}\n/**forgefmt:disable-end*/\n",
        "/**forgefmt:disable-start*/\ncontract  A {}\n/**forgefmt:disable-end*/\n",
        "/*forgefmt:disable-start*/\ncontract  A {}\n/*forgefmt:disable-end*/\n",
        "/**forgefmt:disable-start\nforgefmt:disable-end*/\n",
        "/*forgefmt:disable-start\nforgefmt:disable-end*/\n",
    ] {
        let source = format!("{disabled}/**@notice format me*/\ncontract  B {{}}\n");
        let expected = format!("{disabled}/**\n * @notice format me\n */\ncontract B {{}}\n");
        for wrap_comments in [false, true] {
            let config = Arc::new(FormatterConfig { wrap_comments, ..Default::default() });
            assert_data_eq!(format(&source, Path::new("test.sol"), config), expected.clone());
        }
    }
}

#[test]
fn disable_directives_between_comments_preserve_doc_comments() {
    let disabled = "// before\n// forgefmt:disable-start\n// inside\ncontract  A {}\n// inside\n// forgefmt:disable-end\n// after\n";
    let source = format!("{disabled}/**@notice format me*/\ncontract  B {{}}\n");
    let expected = format!("{disabled}/**\n * @notice format me\n */\ncontract B {{}}\n");
    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig { wrap_comments, ..Default::default() });
        assert_data_eq!(format(&source, Path::new("test.sol"), config), expected.clone());
    }
}

#[test]
fn directive_like_text_preserves_doc_comments() {
    for prefix in [
        "// mention forgefmt: disable-start\n",
        "// forgefmt: disable-start-invalid\n",
        "/* mention forgefmt: disable-start */\n",
        "contract A {\n    string constant TEXT = \"forgefmt: disable-start\";\n}\n\n",
    ] {
        let source = format!("{prefix}/**@notice format me*/\ncontract  B {{}}\n");
        let expected = format!("{prefix}/**\n * @notice format me\n */\ncontract B {{}}\n");
        for wrap_comments in [false, true] {
            let config = Arc::new(FormatterConfig { wrap_comments, ..Default::default() });
            assert_data_eq!(format(&source, Path::new("test.sol"), config), expected.clone());
        }
    }
}

#[test]
fn doc_style_conversion_preserves_disable_directives() {
    let source = "/// @notice Before\n/// forgefmt: disable-start\ncontract  A {}\n/// forgefmt: disable-end\n/// @notice After\ncontract  B {}\n";
    let expected = "/// @notice Before\n/// forgefmt: disable-start\ncontract  A {}\n/// forgefmt: disable-end\n/// @notice After\ncontract B {}\n";
    for wrap_comments in [true, false] {
        let config = Arc::new(FormatterConfig {
            wrap_comments,
            docs_style: DocCommentStyle::Block,
            ..Default::default()
        });
        assert_data_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn doc_style_conversion_preserves_directive_doc_groups() {
    let source = "/// @notice Before\n/// forgefmt:disable-end\n/// @dev After\ncontract  A {}\n";
    let expected = "/// @notice Before\n/// forgefmt:disable-end\n/// @dev After\ncontract A {}\n";
    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig {
            wrap_comments,
            docs_style: DocCommentStyle::Block,
            ..Default::default()
        });
        assert_data_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn doc_style_conversion_preserves_single_item_directives() {
    for directive in ["disable-next-item", "disable-line"] {
        let source = format!(
            "/// @notice Before\n/// forgefmt:                     {directive}\n/// @dev After\ncontract  A {{}}\n\n/// @notice Unrelated\ncontract  B {{}}\n"
        );
        for docs_style in [DocCommentStyle::Preserve, DocCommentStyle::Line, DocCommentStyle::Block]
        {
            let unrelated = if docs_style == DocCommentStyle::Block {
                "/**\n * @notice Unrelated\n */"
            } else {
                "/// @notice Unrelated"
            };
            let expected = format!(
                "/// @notice Before\n/// forgefmt:                     {directive}\n/// @dev After\ncontract  A {{}}\n\n{unrelated}\ncontract B {{}}\n"
            );
            for wrap_comments in [false, true] {
                let config = Arc::new(FormatterConfig {
                    wrap_comments,
                    docs_style,
                    line_length: 40,
                    ..Default::default()
                });
                assert_data_eq!(format(&source, Path::new("test.sol"), config), expected.clone());
            }
        }
    }
}

#[test]
fn doc_style_conversion_preserves_next_line_directive_target() {
    let source =
        "/// @notice Before\n/// forgefmt: disable-next-line\n/// @dev After\ncontract  A {}\n";
    let expected =
        "/// @notice Before\n/// forgefmt: disable-next-line\n/// @dev After\ncontract A {}\n";
    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig {
            wrap_comments,
            docs_style: DocCommentStyle::Block,
            line_length: 20,
            ..Default::default()
        });
        assert_data_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn doc_style_conversion_preserves_trailing_directive_doc_groups() {
    let source =
        "contract A {} /// forgefmt: disable-next-item\n/// @notice Before\ncontract  B {}\n";
    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig {
            wrap_comments,
            docs_style: DocCommentStyle::Block,
            ..Default::default()
        });
        assert_data_eq!(format(source, Path::new("test.sol"), config), source);
    }
}

#[test]
fn directive_doc_groups_are_separate_from_regular_comments() {
    let source = "// A long regular comment with enough words to exceed the configured width.\n/// @notice Before\n/// forgefmt:disable-end\n/// @dev After\ncontract  A {}\n";
    for wrap_comments in [false, true] {
        let regular = if wrap_comments {
            "// A long regular comment with enough\n// words to exceed the configured width."
        } else {
            "// A long regular comment with enough words to exceed the configured width."
        };
        let expected = format!(
            "{regular}\n/// @notice Before\n/// forgefmt:disable-end\n/// @dev After\ncontract A {{}}\n"
        );
        let config = Arc::new(FormatterConfig {
            wrap_comments,
            docs_style: DocCommentStyle::Block,
            line_length: 40,
            ..Default::default()
        });
        assert_data_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn doc_style_conversion_keeps_adjacent_regular_comments() {
    let source = "contract A {\n    /// @notice a\n    // regular note\n    function f() external {}\n\n    // regular note\n    /// @notice b\n    function g() external {}\n\n    /// @notice c\n    //\n    function h() external {}\n}\n";
    let expected = "contract A {\n    /**\n     * @notice a\n     */\n    // regular note\n    function f() external {}\n\n    // regular note\n    /**\n     * @notice b\n     */\n    function g() external {}\n\n    /**\n     * @notice c\n     */\n    //\n    function h() external {}\n}\n";
    for wrap_comments in [false, true] {
        let config = Arc::new(FormatterConfig {
            wrap_comments,
            docs_style: DocCommentStyle::Block,
            ..Default::default()
        });
        assert_data_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn doc_style_conversion_replaces_line_terminators() {
    for terminator in ['\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'] {
        let source = format!(
            "contract A {{\n    /**\n     * @notice a{terminator}b\n     */\n    function f() external {{}}\n}}\n"
        );
        let expected = "contract A {\n    /// @notice a b\n    function f() external {}\n}\n";
        let config =
            Arc::new(FormatterConfig { docs_style: DocCommentStyle::Line, ..Default::default() });
        assert_data_eq!(format(&source, Path::new("test.sol"), config), expected);
    }
}

// Multi-byte whitespace before the text of a doc block line used to panic on a byte offset inside
// that whitespace.
#[test]
fn doc_block_line_starting_with_multibyte_whitespace() {
    for whitespace in ['\u{a0}', '\u{2028}', '\u{3000}'] {
        let source = format!(
            "contract A {{\n    /**\n     * a\n{whitespace}b\n     */\n    function f() external {{}}\n}}\n"
        );
        let expected =
            "contract A {\n    /**\n     * a\n     * b\n     */\n    function f() external {}\n}\n";
        assert_data_eq!(format(&source, Path::new("test.sol"), Default::default()), expected);
    }
}

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata")
}

fn test_directory(base_name: &str) {
    init_tracing();
    let dir = tests_dir().join(base_name);
    let mut original = fs::read_to_string(dir.join("original.sol")).unwrap();
    if cfg!(windows) {
        original = original.replace("\r\n", "\n");
    }
    let mut handles = vec![];
    for res in dir.read_dir().unwrap() {
        let entry = res.unwrap();
        let path = entry.path();

        let filename = path.file_name().and_then(|name| name.to_str()).unwrap();
        if filename == "original.sol" {
            continue;
        }
        assert!(path.is_file(), "expected file: {path:?}");
        assert!(filename.ends_with("fmt.sol"), "unknown file: {path:?}");

        let mut expected = fs::read_to_string(&path).unwrap();
        if cfg!(windows) {
            expected = expected
                .replace("\r\n", "\n")
                .replace(r"\'", r"/'")
                .replace(r#"\""#, r#"/""#)
                .replace("\\\n", "/\n");
        }

        // The majority of the tests were written with the assumption that the default value for max
        // line length is `80`. Preserve that to avoid rewriting test logic.
        let default_config = FormatterConfig { line_length: 80, ..Default::default() };

        let mut config = toml::Value::try_from(default_config).unwrap();
        let config_table = config.as_table_mut().unwrap();
        let mut comments_end = 0;
        for (i, line) in expected.lines().enumerate() {
            let line_num = i + 1;
            let Some(entry) = line
                .strip_prefix("//")
                .and_then(|line| line.trim().strip_prefix("config:"))
                .map(str::trim)
            else {
                break;
            };

            let values = match toml::from_str::<toml::Value>(entry) {
                Ok(toml::Value::Table(table)) => table,
                r => panic!("invalid fmt config item in {filename} at {line_num}: {r:?}"),
            };
            config_table.extend(values);

            comments_end += line.len() + 1;
        }
        let config = Arc::new(
            config
                .try_into::<FormatterConfig>()
                .unwrap_or_else(|err| panic!("invalid test config for {filename}: {err}")),
        );

        let original = original.clone();
        let tname = format!("{base_name}/{filename}");
        let spawn = move || {
            test_formatter(&path, config.clone(), &original, &expected, comments_end);
        };
        handles.push(std::thread::Builder::new().name(tname).spawn(spawn).unwrap());
    }
    let results = handles.into_iter().map(|h| h.join()).collect::<Vec<_>>();
    for result in results {
        result.unwrap();
    }
}

fn test_formatter(
    expected_path: &Path,
    config: Arc<FormatterConfig>,
    source: &str,
    expected_source: &str,
    comments_end: usize,
) {
    let path = &*expected_path.with_file_name("original.sol");
    let expected_data = || Data::read_from(expected_path, None).raw();

    let mut source_formatted = format(source, path, config.clone());
    // Inject `expected`'s comments, if any, so we can use the expected file as a snapshot.
    source_formatted.insert_str(0, &expected_source[..comments_end]);
    assert_data_eq!(&source_formatted, expected_data());
    assert_eof(&source_formatted);

    let mut expected_content = std::fs::read_to_string(expected_path).unwrap();
    if cfg!(windows) {
        expected_content = expected_content.replace("\r\n", "\n");
    }
    let expected_formatted = format(&expected_content, expected_path, config);
    assert_data_eq!(&expected_formatted, expected_data());
    assert_eof(expected_source);
    assert_eof(&expected_formatted);
}

fn test_all_dirs_are_declared(dirs: &[&str]) {
    let mut undeclared = vec![];
    for actual_dir in tests_dir().read_dir().unwrap().filter_map(Result::ok) {
        let path = actual_dir.path();
        assert!(path.is_dir(), "expected directory: {path:?}");
        let actual_dir_name = path.file_name().unwrap().to_str().unwrap();
        if !dirs.contains(&actual_dir_name) {
            undeclared.push(actual_dir_name.to_string());
        }
    }
    assert!(
        undeclared.is_empty(),
        "the following test directories are not declared in the test suite macro call: {undeclared:#?}"
    )
}

macro_rules! fmt_tests {
    ($($(#[$attr:meta])* $dir:ident),+ $(,)?) => {
        #[test]
        fn all_dirs_are_declared() {
            test_all_dirs_are_declared(&[$(stringify!($dir)),*]);
        }

        $(
            #[allow(non_snake_case)]
            #[test]
            $(#[$attr])*
            fn $dir() {
                test_directory(stringify!($dir));
            }
        )+
    };
}

fmt_tests! {
    #[ignore = "annotations are not valid Solidity"]
    Annotation,
    ArrayExpressions,
    AssignmentMemberChain,
    BlockComments,
    BlockCommentsFunction,
    CallOptionsAssign,
    CommentEmptyLine,
    ConditionalOperatorExpression,
    ConstructorDefinition,
    ConstructorModifierStyle,
    ContractDefinition,
    DocComments,
    DoWhileStatement,
    EmitStatement,
    EnumDefinition,
    EnumVariants,
    ErrorDefinition,
    EventDefinition,
    FnAttributeComment,
    ForStatement,
    FunctionCall,
    FunctionCallArgsStatement,
    FunctionDefinition,
    FunctionDefinitionWithFunctionReturns,
    FunctionType,
    HexUnderscore,
    IfStatement,
    IfStatement2,
    IfStatement3,
    IfStatementLongCondition,
    IfStatementMultilineCall,
    ImportDirective,
    IndexedAssignment,
    InlineDisable,
    IntTypes,
    LineComments,
    LiteralExpression,
    MappingNamedParams,
    MappingType,
    MemberChainIndent,
    MethodChain,
    MethodChainCallOptions,
    MixedBlockComments,
    ModifierDefinition,
    NamedCallArgsInChain,
    NestedNamedCallArgumentChain,
    NamedFunctionCallExpression,
    NonKeywords,
    NumberLiteralUnderscore,
    OperatorExpressions,
    PragmaDirective,
    Repros,
    ReprosCalls,
    ReprosFunctionDefs,
    ReturnStatement,
    RevertNamedArgsStatement,
    RevertStatement,
    SimpleComments,
    SortedImports,
    StatementBlock,
    StatementBlockBodyComments,
    StatementBlockModes,
    StatementBlockSafety,
    StructDefinition,
    StructFieldAccess,
    ThisExpression,
    #[ignore = "Solar errors when parsing inputs with trailing commas"]
    TrailingComma,
    TryStatement,
    TypeDefinition,
    UnitExpression,
    UsingDirective,
    VariableAssignment,
    VariableDefinition,
    WhileStatement,
    Yul,
    YulInlineBlock,
    YulStrings,
}

#[test]
fn test_override_state_variable_without_initializer_does_not_leak_indent() {
    init_tracing();

    let cases = [
        (
            "top-level items after override variable",
            r#"pragma solidity ^0.8.28;

contract BaseStorage {
  uint256 public total;
}

contract ChildStorage is BaseStorage {
  uint256 public override total;
}

struct Info {
  uint256 a;
}

function topLevel(uint256 value) pure returns (uint256) {
  return value;
}
"#,
            r#"pragma solidity ^0.8.28;

contract BaseStorage {
    uint256 public total;
}

contract ChildStorage is BaseStorage {
    uint256 public override total;
}

struct Info {
    uint256 a;
}

function topLevel(uint256 value) pure returns (uint256) {
    return value;
}
"#,
        ),
        (
            "contract member after override variable",
            r#"pragma solidity ^0.8.28;

contract BaseStorage {
  uint256 public total;
}

contract ChildStorage is BaseStorage {
  uint256 public override total;
  uint256 public next;
}
"#,
            r#"pragma solidity ^0.8.28;

contract BaseStorage {
    uint256 public total;
}

contract ChildStorage is BaseStorage {
    uint256 public override total;
    uint256 public next;
}
"#,
        ),
        (
            "override path list without initializer",
            r#"pragma solidity ^0.8.28;

contract BaseA {
  uint256 public total;
}

contract BaseB {
  uint256 public total;
}

contract ChildStorage is BaseA, BaseB {
  uint256 public override(BaseA, BaseB) total;
}

error AfterOverride(uint256 value);
"#,
            r#"pragma solidity ^0.8.28;

contract BaseA {
    uint256 public total;
}

contract BaseB {
    uint256 public total;
}

contract ChildStorage is BaseA, BaseB {
    uint256 public override(BaseA, BaseB) total;
}

error AfterOverride(uint256 value);
"#,
        ),
        (
            "override variable with initializer",
            r#"pragma solidity ^0.8.28;

contract BaseStorage {
  uint256 public total;
}

contract ChildStorage is BaseStorage {
  uint256 public override total = 0;
}

struct AfterInitializer {
  uint256 a;
}
"#,
            r#"pragma solidity ^0.8.28;

contract BaseStorage {
    uint256 public total;
}

contract ChildStorage is BaseStorage {
    uint256 public override total = 0;
}

struct AfterInitializer {
    uint256 a;
}
"#,
        ),
    ];

    let fmt_config = Arc::new(FormatterConfig::default());
    let path = Path::new("override-indent.sol");

    for (case, source, expected) in cases {
        let formatted = format(source, path, fmt_config.clone());
        assert_eq!(formatted, expected, "{case}");
    }
}

#[test]
fn size_estimate_ignores_literal_contents() {
    for (line_length, bracket_spacing, literal, control) in [
        (55, true, "{a}{b}{c}{d}", "abcdefghijkl"),
        (59, false, "uint uint uint uint", "word word word word"),
    ] {
        let config =
            Arc::new(FormatterConfig { line_length, bracket_spacing, ..Default::default() });
        let source = format!(
            "contract C {{ function f(uint a) external pure returns (bytes memory) {{ bytes memory encoded = abi.encode(\"{literal}\", a, a, a); return encoded; }} }}\n"
        );
        let control_source = source.replace(literal, control);
        let expected = format(&control_source, Path::new("test.sol"), config.clone())
            .replace(control, literal);
        assert_eq!(format(&source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn brace_spacing_size_estimate_handles_tabs() {
    let config =
        Arc::new(FormatterConfig { line_length: 120, bracket_spacing: true, ..Default::default() });
    let source = r#"contract C {
    function f() external {
        executions = factory({	a: assetAddress, b: receiver, c: amountToSend, d: currentNonce, e: expiryTime, f: requiredFee	});
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        executions =
            factory({ a: assetAddress, b: receiver, c: amountToSend, d: currentNonce, e: expiryTime, f: requiredFee });
    }
}
"#;

    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn concatenated_string_trailing_comment_stays_after_last_literal() {
    let source = r#"contract C {
    function f() public pure returns (bytes memory) {
        return bytes.concat(
            "abc"
            "123456789012345678901234567890123456789012345678901234567890" // Longer than 32 bytes
        );
    }
}
"#;
    let expected = r#"contract C {
    function f() public pure returns (bytes memory) {
        return
            bytes.concat(
                "abc" "123456789012345678901234567890123456789012345678901234567890" // Longer than 32 bytes
            );
    }
}
"#;

    assert_eq!(
        format(source, Path::new("concatenated-string.sol"), Arc::new(FormatterConfig::default())),
        expected
    );
}

#[test]
fn for_normalization_is_stable() {
    for (header, source_body, normalized_body, inline_length) in [
        ("for(uint i=0;i<n;i++)", "n++;", "n++;", 45),
        ("for(uint i=0;i<n;i++)", "n += uint(n);", "n += uint256(n);", 57),
    ] {
        let source = format!(
            "contract C {{ function f() external {{ uint256 n; {header} {source_body} }} }}"
        );
        for style in [SingleLineBlockStyle::Preserve, SingleLineBlockStyle::Single] {
            for line_length in [inline_length - 1, inline_length] {
                let body = if line_length < inline_length {
                    format!("{{\n            {normalized_body}\n        }}")
                } else {
                    normalized_body.into()
                };
                let expected = format!(
                    "contract C {{\n    function f() external {{\n        uint256 n;\n        for (uint256 i = 0; i < n; i++) {body}\n    }}\n}}\n"
                );
                let config = Arc::new(FormatterConfig {
                    line_length,
                    single_line_statement_blocks: style,
                    ..Default::default()
                });
                assert_eq!(format(&source, Path::new("test.sol"), config), expected);
            }
        }
    }
}

#[test]
fn existing_condition_layouts_are_preserved() {
    for (source, expected) in [
        (
            r#"contract C {
    function f() external {
        if (_sel == this.superchainConfigProxy.selector) _superchainConfigProxy = _addr;
        else if (_sel == this.delayedWethPermissionlessGameProxy.selector) _delayedWethPermissionlessGameProxy = _addr;
        else revert("unknown address selector");
    }
}
"#,
            None,
        ),
        // The header ends at column 119, so the body does not fit beside it.
        (
            r#"contract C {
    function f() external {
        for (uint256 i; i < logs.length; ++i) {
            Vm.Log memory entry = logs[i];
            if (entry.emitter != address(hook) || entry.topics.length == 0 || entry.topics[0] != NATIVE_FEE_PAID_TOPIC) continue;
            ++count;
        }
    }
}
"#,
            Some(
                r#"contract C {
    function f() external {
        for (uint256 i; i < logs.length; ++i) {
            Vm.Log memory entry = logs[i];
            if (entry.emitter != address(hook) || entry.topics.length == 0 || entry.topics[0] != NATIVE_FEE_PAID_TOPIC)
            {
                continue;
            }
            ++count;
        }
    }
}
"#,
            ),
        ),
    ] {
        let config = Arc::new(FormatterConfig { line_length: 120, ..Default::default() });
        assert_eq!(format(source, Path::new("test.sol"), config), expected.unwrap_or(source));
    }
}

/// Records statement nesting while ignoring braces around a single non-declaration statement.
fn statement_structure(source: &str) -> String {
    let mut compiler = Compiler::new(
        solar::interface::Session::builder().with_buffer_emitter(Default::default()).build(),
    );
    compiler.enter_mut(|c| {
        let file = c
            .sess()
            .source_map()
            .new_source_file(solar::interface::source_map::FileName::Stdin, source)
            .unwrap();
        let mut parser = c.parse();
        parser.set_resolve_imports(false);
        parser.add_file(file.clone());
        parser.parse();
        c.dcx().has_errors().unwrap();
        let gcx = c.gcx();
        let (_, source) = gcx.get_ast_source(&file.name).unwrap();
        let mut visitor = StatementStructure::default();
        let _ = visitor.visit_source_unit(source.ast.as_ref().unwrap());
        visitor.0
    })
}

#[derive(Default)]
struct StatementStructure(String);

impl<'ast> Visit<'ast> for StatementStructure {
    type BreakValue = ();

    fn visit_stmt(&mut self, stmt: &'ast ast::Stmt<'ast>) -> ControlFlow<Self::BreakValue> {
        if let ast::StmtKind::Block(block) = &stmt.kind
            && let [child] = block.stmts.as_slice()
            && !matches!(child.kind, ast::StmtKind::DeclSingle(_) | ast::StmtKind::DeclMulti(..))
        {
            return self.visit_stmt(child);
        }
        write!(self.0, "{:?}", std::mem::discriminant(&stmt.kind)).unwrap();
        self.walk_stmt(stmt)?;
        self.0.push(')');
        ControlFlow::Continue(())
    }
}

#[test]
fn inlined_loops_preserve_else_binding() {
    for then in [
        "for (;;) { if (b) x(); }",
        "{ for (;;) { if (b) x(); } }",
        "for (;;) while (b) { if (c) x(); }",
        "while (b) for (;;) { if (c) x(); }",
        "for (;;) { if (b) x(); else y(); }",
        "for (;;) { if (b) { if (c) x(); } else y(); }",
    ] {
        let source =
            format!("contract C {{ function f() external {{ if (a) {then} else z(); }} }}");
        let expected = statement_structure(&source);
        for style in [SingleLineBlockStyle::Preserve, SingleLineBlockStyle::Single] {
            let config = Arc::new(FormatterConfig {
                line_length: 120,
                single_line_statement_blocks: style,
                ..Default::default()
            });
            let actual = format(&source, Path::new("test.sol"), config);
            assert_eq!(expected, statement_structure(&actual), "{style:?}\n{source}\n{actual}");
        }
    }
}

#[test]
fn for_header_at_line_limit_keeps_nested_body_stable() {
    let source = "contract C { function f() external { for (uint i=0;i<n;++i) { while (b) { if (c) x(); } } y(); } }";
    let expected = "contract C {\n    function f() external {\n        for (uint256 i = 0; i < n; ++i) {\n            while (b) if (c) x();\n        }\n        y();\n    }\n}\n";
    for style in [SingleLineBlockStyle::Preserve, SingleLineBlockStyle::Single] {
        let config = Arc::new(FormatterConfig {
            line_length: 40,
            single_line_statement_blocks: style,
            ..Default::default()
        });
        assert_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn body_trailing_block_comment_spacing_keeps_braces() {
    let expected = "contract C {\n    function f() external {\n        for (;;) {\n            break; /* aaaaaaaaa bbbbbbbbb */\n        }\n    }\n}\n";
    let config = Arc::new(FormatterConfig {
        line_length: 40,
        single_line_statement_blocks: SingleLineBlockStyle::Single,
        ..Default::default()
    });
    for spacing in ["", " "] {
        let source = format!(
            "contract C {{ function f() external {{ for (;;) {{ break;{spacing}/* aaaaaaaaa bbbbbbbbb */ }} }} }}"
        );
        assert_eq!(format(&source, Path::new("test.sol"), config.clone()), expected);
    }
}

#[test]
fn for_body_assignment_spacing_is_stable() {
    for (nested, line_lengths, paddings) in [
        (false, &[36, 37][..], &[20][..]),
        (false, &[40][..], &[65_516][..]),
        (true, &[40][..], &[20, 65_516][..]),
    ] {
        let statement = if nested { "g(variable = h() + b);" } else { "variable = g() + b;" };
        for &padding in paddings {
            let spacing = " ".repeat(padding);
            let body = if nested {
                format!("g(variable = h({spacing}) + b);")
            } else {
                format!("variable = g({spacing}) + b;")
            };
            let source = format!(
                "contract C {{ function f(uint256 b) external {{ uint256 variable; for (;;) {body} }} }}"
            );
            for &line_length in line_lengths {
                let body = if line_length == 36 {
                    format!("for (;;) {{\n            {statement}\n        }}")
                } else {
                    format!("for (;;) {statement}")
                };
                let expected = format!(
                    "contract C {{\n    function f(uint256 b) external {{\n        uint256 variable;\n        {body}\n    }}\n}}\n"
                );
                for style in [SingleLineBlockStyle::Preserve, SingleLineBlockStyle::Single] {
                    let config = Arc::new(FormatterConfig {
                        line_length,
                        single_line_statement_blocks: style,
                        ..Default::default()
                    });
                    assert_eq!(format(&source, Path::new("test.sol"), config), expected);
                }
            }
        }
    }
}

#[test]
fn for_nested_body_tail_comments_keep_braces() {
    for header in ["while (a)", "if (a)"] {
        let source = format!(
            r#"contract C {{
    function f(bool a) external {{
        for (;;) {{
            {header} {{
                break; // tail
            }}
        }}
    }}
}}
"#
        );
        let expected = format!(
            r#"contract C {{
    function f(bool a) external {{
        for (;;) {{
            {header} break; // tail
        }}
    }}
}}
"#
        );
        let config = Arc::new(FormatterConfig {
            single_line_statement_blocks: SingleLineBlockStyle::Single,
            ..Default::default()
        });
        assert_data_eq!(format(&source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn fractional_and_wide_number_literals() {
    let source = "contract C { function f() external { 1.25e-2; 1e100; 1.2e3; } }";
    let expected = "contract C {\n    function f() external {\n        1.25e-2;\n        1e100;\n        1.2e3;\n    }\n}\n";
    assert_eq!(format(source, Path::new("test.sol"), Arc::default()), expected);
}

#[test]
fn trailing_comment_before_fn_body_is_idempotent() {
    let cases = [
        (
            "contract C {\n    function f() internal returns (uint256 a) // note\n    {\n        a = 1;\n    }\n}\n",
            IndentStyle::Space,
        ),
        (
            "contract C {\n    function f() internal returns (uint256 a) // note\n    {\n        a = 1;\n    }\n}\n",
            IndentStyle::Tab,
        ),
        ("function f() pure returns (uint256 a) // note\n{ a = 1; }\n", IndentStyle::Space),
        ("function f() pure returns (uint256 a) // note\n{ a = 1; }\n", IndentStyle::Tab),
        (
            "contract C {\n    function f() internal returns (uint256 a) /* note */ {\n        a = 1;\n    }\n}\n",
            IndentStyle::Space,
        ),
    ];
    for (source, style) in cases {
        let config = Arc::new(FormatterConfig { style, ..Default::default() });
        let once = format(source, Path::new("test.sol"), config.clone());
        let twice = format(&once, Path::new("test.sol"), config);
        assert_eq!(once, twice, "not idempotent for {source:?} ({style:?})\n{once}");
    }
}

#[test]
fn own_line_comment_in_call_options_args_is_idempotent() {
    let cases = [
        (
            "contract C { function f() external { target{value: v}({\n // first\n x: a, y: b }); } }\n",
            "contract C {\n    function f() external {\n        target{value: v}({\n            // first\n            x: a, y: b\n        });\n    }\n}\n",
        ),
        (
            "contract C { function f() external { target{value: v}(\n // first\n a, b); } }\n",
            "contract C {\n    function f() external {\n        target{value: v}(\n            // first\n            a, b\n        );\n    }\n}\n",
        ),
        // Runs of comments keep their existing handling.
        (
            "contract C { function f() external { target{value: v}({\n // first\n /* second */ x: a, y: b }); } }\n",
            "contract C {\n    function f() external {\n        target{value: v}({\n            // first\n        /* second */ x: a, y: b\n        });\n    }\n}\n",
        ),
        (
            "contract C { function f() external { target{value: v}(\n // first\n /* second */ a, b); } }\n",
            "contract C {\n    function f() external {\n        target{value: v}(\n            // first\n        /* second */ a, b\n        );\n    }\n}\n",
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(
            format(source, Path::new("test.sol"), Arc::new(FormatterConfig::default())),
            expected
        );
    }
}

#[test]
fn wrapped_for_header_keeps_body_braces() {
    let source = "contract C { function f() external { for (uint i = f() + g(); i < n; i += 2) x = g() + b; y(); } }";
    let expected = r#"contract C {
    function f() external {
        for (
            uint256 i = f() + g(); i < n; i += 2) {
            x = g() + b;
        }
        y();
    }
}
"#;
    for style in [SingleLineBlockStyle::Preserve, SingleLineBlockStyle::Single] {
        let config = Arc::new(FormatterConfig {
            line_length: 50,
            single_line_statement_blocks: style,
            ..Default::default()
        });
        assert_eq!(format(source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn body_tail_comments_keep_braces() {
    for header in ["for (;;)", "if (a)", "while (a)"] {
        let source = format!(
            "contract C {{ function f() external {{ {header} {{ x = g() /* tail */; }} y(); }} }}"
        );
        let expected = format!(
            "contract C {{\n    function f() external {{\n        {header} {{\n            x = g(); /* tail */\n        }}\n        y();\n    }}\n}}\n"
        );
        let config = Arc::new(FormatterConfig {
            single_line_statement_blocks: SingleLineBlockStyle::Single,
            ..Default::default()
        });
        assert_eq!(format(&source, Path::new("test.sol"), config), expected);
    }
}

#[test]
fn nested_for_headers_keep_parent_braces() {
    for (prefix, line_length, expected_body) in [
        ("if(a)", 50, "if (a) {\n            for (uint256 i = 0; i < n; ++i) x();\n        }"),
        (
            "while(a)",
            53,
            "while (a) {\n            for (uint256 i = 0; i < n; ++i) x();\n        }",
        ),
        (
            "if(a)while(b)",
            61,
            "if (a) {\n            while (b) {\n                for (uint256 i = 0; i < n; ++i) x();\n            }\n        }",
        ),
    ] {
        let source = format!(
            "contract C {{ function f() external {{ {prefix}for(uint i=0;i<n;++i)x(); y(); }} }}"
        );
        let expected = format!(
            "contract C {{\n    function f() external {{\n        {expected_body}\n        y();\n    }}\n}}\n"
        );
        for style in [SingleLineBlockStyle::Preserve, SingleLineBlockStyle::Single] {
            let config = Arc::new(FormatterConfig {
                line_length,
                single_line_statement_blocks: style,
                ..Default::default()
            });
            assert_eq!(format(&source, Path::new("test.sol"), config), expected);
        }
    }
}

#[test]
fn assignment_rhs_leading_comment_keeps_member_chain_layout() {
    let source = "contract C { function f() external { value = /* lead */ factory.first(\na, b\n).second(); } }";
    let expected = r#"contract C {
    function f() external {
        value = /* lead */
            factory.first(a, b).second();
    }
}
"#;
    let config =
        Arc::new(FormatterConfig { line_length: 46, bracket_spacing: true, ..Default::default() });
    assert_data_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn preserve_statement_body_line_breaks() {
    for header in ["for (;;)", "if (a)", "while (a)"] {
        for (spacing, body) in [
            (" ", " x();"),
            ("\n", " {\n            x();\n        }"),
            ("\r\n", " {\n            x();\n        }"),
        ] {
            let source =
                format!("contract C {{ function f() external {{ {header}{spacing}x(); }} }}");
            let expected = format!(
                "contract C {{\n    function f() external {{\n        {header}{body}\n    }}\n}}\n"
            );
            assert_data_eq!(format(&source, Path::new("test.sol"), Arc::default()), expected);
        }
    }
}

#[test]
fn wrapped_line_tail_comment_keeps_for_body_braces() {
    let source = r#"contract C { function f() external { for (;;) { break; // aaaaaaaaa bbbbbbbbb ccccccccc ddddddddd eeeeeeeee fffffffff
} y(); } }
"#;
    let expected = r#"contract C {
    function f() external {
        for (;;) {
            break; // aaaaaaaaa bbbbbbbbb ccccccccc
            // ddddddddd eeeeeeeee fffffffff
        }
        y();
    }
}
"#;
    let config = Arc::new(FormatterConfig {
        line_length: 40,
        wrap_comments: true,
        single_line_statement_blocks: SingleLineBlockStyle::Single,
        ..Default::default()
    });
    assert_data_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[ephyra::test(tests = 64)]
fn ephyra_format_commented_expression(
    #[ephyra(gen = ephyra::gens::vec(ephyra::any::<bool>()).len(1..=12))] line_comments: Vec<bool>,
    #[ephyra(gen = ephyra::gens::int(40..=120usize))] width: usize,
) {
    let mut source =
        String::from("contract C { function f(uint x) external pure returns (uint) { return x");
    for (i, &line) in line_comments.iter().enumerate() {
        if line {
            writeln!(source, " + // marker_{i}_").unwrap();
        } else {
            write!(source, " + /* marker_{i}_ */ ").unwrap();
        }
        write!(source, "{i}").unwrap();
    }
    source.push_str("; } }");
    let config = Arc::new(FormatterConfig { line_length: width, ..Default::default() });
    let path = Path::new("test.sol");
    let formatted = format(&source, path, config.clone());
    for i in 0..line_comments.len() {
        assert_eq!(formatted.matches(&format!("marker_{i}_")).count(), 1, "{formatted}");
    }
    assert_eq!(format(&formatted, path, config), formatted);
}

#[test]
fn function_header_layout_measures_printed_int_types() {
    // With `int_types = "short"` the header is printed with `uint` and fits in 120 columns, so the
    // first pass must not split the parameters because the source spells `uint256`.
    let source = r#"contract C {
    function initCode(address implementation_, bytes32 salt_, uint256 chainId_, address tokenContract_, uint256 tokenId_) internal pure returns (bytes memory result) {}
}
"#;
    let expected = r#"contract C {
    function initCode(address implementation_, bytes32 salt_, uint chainId_, address tokenContract_, uint tokenId_)
        internal
        pure
        returns (bytes memory result)
    {}
}
"#;
    let config = Arc::new(FormatterConfig { int_types: IntTypes::Short, ..Default::default() });
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config), expected);
}

#[test]
fn function_header_returns_layout_measures_printed_int_types() {
    // `multiline_func_header = all` also sizes the return variables, which are printed as
    // `uint256` although the source spells `uint`.
    let source = r#"contract C {
    function fabcdefghijklmnopqr(uint a, uint b, address c, int d) external view returns (uint x, uint y) {}
}
"#;
    let expected = r#"contract C {
    function fabcdefghijklmnopqr(
        uint256 a,
        uint256 b,
        address c,
        int256 d
    )
        external
        view
        returns (uint256 x, uint256 y)
    {}
}
"#;
    let config = Arc::new(FormatterConfig {
        multiline_func_header: MultilineFuncHeaderStyle::All,
        ..Default::default()
    });
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config), expected);
}

#[test]
fn variable_layout_measures_printed_int_types() {
    // `uint` is printed as `uint256` by default, so the declaration is three columns wider than the
    // source and the initializer has to move to its own line on the first pass.
    let source = r#"contract C {
    function f() external {
        uint shares = _isRedeemAsync() ? _consumeClaimableWithdraw(assets, ownerOrController) : previewWithdraw(assets);
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        uint256 shares =
            _isRedeemAsync() ? _consumeClaimableWithdraw(assets, ownerOrController) : previewWithdraw(assets);
    }
}
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    assert_eq!(format(source, path, config.clone()), expected);
    assert_eq!(format(expected, path, config), expected);
}
