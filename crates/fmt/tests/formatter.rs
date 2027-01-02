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

/// Asserts that formatting the source, with any line ending, gives the expected output.
#[track_caller]
fn assert_formatted(source: &str, expected: &str) {
    assert_formatted_with(FormatterConfig::default(), source, expected);
}

/// Asserts the same as [`assert_formatted`] for other options.
#[track_caller]
fn assert_formatted_with(config: FormatterConfig, source: &str, expected: &str) {
    let config = Arc::new(config);
    for line_break in ["\n", "\r\n"] {
        let source = source.replace('\n', line_break);
        let formatted = format(&source, Path::new("test.sol"), config.clone());
        assert_eq!(formatted.replace("\r\n", "\n"), expected);
    }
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
            uint256 i = 0; /* detail
                           more */ // after init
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
    // Each directive covers only part of a statement. A simple statement is copied as a whole then,
    // and the others are printed while their disabled line is copied verbatim. The copy must not
    // repeat a keyword or operator that the printer already printed.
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
        if (kind == 1) {
            a();
        }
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
fn disabled_lines_are_copied_with_any_line_ending() {
    let expected = r#"contract C {
    uint256 a;
    uint256   b; // forgefmt: disable-line

    function   f(  ) public { // forgefmt: disable-line
        g();
        g(  ); // forgefmt: disable-line
        g(  ); // forgefmt: disable-line
        g(
            a,
            b   + 1 // forgefmt: disable-line
        );
        for (uint256 i; i < a; i++) {
            g();
        }
        g(  ); // forgefmt: disable-line
        {
            g();
        }

        return   a; // forgefmt: disable-line
    }
} // end
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    for (line_break, after_directive) in
        [("\n", "\n"), ("  \n", "\n"), ("\r\n", "\r\n"), ("\t\r\n", "\r\n")]
    {
        // Whitespace behind a directive belongs to the copied line.
        let source = expected.replace('\n', line_break).replace(
            &format!("disable-line{line_break}"),
            &format!("disable-line{after_directive}"),
        );
        for source in [&source, source.trim_end()] {
            let formatted = format(source, path, config.clone());
            assert_eq!(formatted.replace("\r\n", "\n"), expected);
        }
    }
}

#[test]
fn crlf_before_the_first_item_is_detected() {
    let source = "// forgefmt: disable-next-line\r\nerror E(uint256   a,\n    uint256   b);\n";
    let expected = "// forgefmt: disable-next-line\r\nerror E(uint256   a,\n    uint256 b\n);\n";
    assert_eq!(format(source, Path::new("test.sol"), Default::default()), expected);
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
    let expected = "contract C {\n    function f() external {\n        for (uint256 i = 0; i < 10; ++i)\n        /* detail.\n        more text. */\n        {}\n    }\n}\n";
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
        this.f{value: 1}(
            /// doc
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
        return bytes.concat(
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
        (
            "contract C { function f() external { target{value: v}({\n // first\n /* second */ x: a, y: b }); } }\n",
            "contract C {\n    function f() external {\n        target{value: v}({\n            // first\n            /* second */ x: a, y: b\n        });\n    }\n}\n",
        ),
        (
            "contract C { function f() external { target{value: v}(\n // first\n /* second */ a, b); } }\n",
            "contract C {\n    function f() external {\n        target{value: v}(\n            // first\n            /* second */ a, b\n        );\n    }\n}\n",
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

#[test]
fn whitespace_after_block_comments_does_not_move_them() {
    let expected = r#"contract C {
    uint256 a; /* trailing */
    uint256 b;
    /* isolated */
    uint256 c;

    function f(
        uint256 x, /* trailing */
        uint256 y
    )
        external
    {
        x = y; /* trailing */
        g(x); /* trailing */
        /* isolated */
        g(y);
    } /* trailing */

    /**
     * doc
     */
    function g(uint256 x) internal {
        assembly {
            /* isolated */
            let y := x /* trailing */
            let z := y
        }
    }
} /* trailing */
"#;
    let config = Arc::new(FormatterConfig::default());
    let path = Path::new("test.sol");
    for line_break in ["\n", " \n", "\t \n", " \r\n"] {
        let source = expected.replace("*/\n", &format!("*/{line_break}"));
        assert_eq!(format(&source, path, config.clone()), expected);
    }
}

#[test]
fn wrapped_comment_does_not_change_the_next_statement() {
    let source = r#"contract C {
    function f() external {
        if (a) {
            // replace facet address with last facet address and delete last facet address
            uint256 lastFacetAddressPosition = ds.facetAddresses.length - 1;
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        if (a) {
            // replace facet address with last facet address and delete last
            // facet address
            uint256 lastFacetAddressPosition = ds.facetAddresses.length - 1;
        }
    }
}
"#;
    let config =
        Arc::new(FormatterConfig { line_length: 80, wrap_comments: true, ..Default::default() });
    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn blank_line_before_the_first_statement_does_not_change_it() {
    let source = |blank_line: &str| {
        format!(
            r#"contract C {{
    function _castVote(uint256 proposalId, address account, uint8 support, string memory reason)
        internal
        returns (uint256)
    {{{blank_line}
        uint256 deltaWeight = super._castVote(proposalId, account, support, reason);
        return deltaWeight;
    }}
}}
"#
        )
    };
    let config = Arc::new(FormatterConfig { line_length: 80, ..Default::default() });
    let path = Path::new("test.sol");
    assert_eq!(format(&source("\n"), path, config.clone()), format(&source(""), path, config));
}

#[test]
fn wrapped_comments_keep_empty_and_unbreakable_lines() {
    let source = r#"contract C {
    /// @notice Withdraws the maximum withdrawable amount from the stream to the provided address.
    ///
    /// Throws when the claim period has not opened.
    /// @author Someone (https://github.com/some-organization/some-repository/blob/main/src/Token.sol)
    ///
    /// @dev Based on
    ///      https://github.com/some-organization/some-repository/blob/main/src/tokens/Token.sol
    ///      with minor changes.
    function f() external {
        // The first line of this comment is too long for the configured width of the lines.
        //
        // keccak256(
        //   "metaSafeBatchTransferFrom(address,address,uint256[],uint256[],bool,bytes)"
        // );
        g();
    }
}
"#;
    let expected = r#"contract C {
    /// @notice Withdraws the maximum withdrawable amount from the stream to the
    /// provided address.
    ///
    /// Throws when the claim period has not opened.
    /// @author Someone
    /// (https://github.com/some-organization/some-repository/blob/main/src/Token.sol)
    ///
    /// @dev Based on
    ///      https://github.com/some-organization/some-repository/blob/main/src/tokens/Token.sol
    ///      with minor changes.
    function f() external {
        // The first line of this comment is too long for the configured width
        // of the lines.
        //
        // keccak256(
        //   "metaSafeBatchTransferFrom(address,address,uint256[],uint256[],bool,bytes)"
        // );
        g();
    }
}
"#;
    let config =
        Arc::new(FormatterConfig { line_length: 80, wrap_comments: true, ..Default::default() });
    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn wrapped_block_comments_do_not_move() {
    let source = r#"contract C {
    function f() external {
        g(a, /** This documentation of an argument is longer than a line of the file. */ b);
        if (a) {
            b = 1; /* some words that are long enough to exceed the line
                      and more words */
        } else /* if (noopBit == SuperAppDefinitions.AFTER_AGREEMENT_TERMINATED_NOOP) */ {
            c = 1;
        }
        if (a) /* some words that are long enough to exceed the line of the condition
                  and more words */ {
            b = 1;
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        g(
            a,
            /**
             * This documentation of an argument is longer than a line of the
             * file.
             */
            b
        );
        if (a) {
            b = 1; /* some words that are long enough to exceed the line
                and more words */
        } /* if (noopBit == SuperAppDefinitions.AFTER_AGREEMENT_TERMINATED_NOOP)
            */ else {
            c = 1;
        }
        if (
            a /* some words that are long enough to exceed the line of the
                condition
                and more words */
        ) {
            b = 1;
        }
    }
}
"#;
    let config =
        Arc::new(FormatterConfig { line_length: 80, wrap_comments: true, ..Default::default() });
    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn yul_blocks_that_exceed_the_line_are_broken() {
    let source = r#"contract C {
    function f() external {
        assembly {
            for { let i } xor(i, l) { i := add(i, 0x20) } { c := add(czb(mload(add(s, i))), c) }
            for { let end := add(srcPtr, dataLength) } lt(srcPtr, end) { srcPtr := add(srcPtr, 32) } {
                x := 1
            }
            for { let i := 0 } lt(i, n) { i := add(i, 1) } { x := add(x, i) }
            switch x
            case 1 { result := mul(uUNIT, 47) }
            case 1000000000000000000000000000000000000 { result := mul(uUNIT, 47) }
            case 10000000000000000000000000000000000000000000000000000000000000 { result := 2 }
            case 0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef { result := 1 }
            default { result := mul(uUNIT, 47) }
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        assembly {
            for { let i } xor(i, l) { i := add(i, 0x20) } {
                c := add(czb(mload(add(s, i))), c)
            }
            for { let end := add(srcPtr, dataLength) } lt(srcPtr, end) {
                srcPtr := add(srcPtr, 32)
            } {
                x := 1
            }
            for { let i := 0 } lt(i, n) { i := add(i, 1) } { x := add(x, i) }
            switch x
            case 1 { result := mul(uUNIT, 47) }
            case 1000000000000000000000000000000000000 {
                result := mul(uUNIT, 47)
            }
            case 10000000000000000000000000000000000000000000000000000000000000 {
                result := 2
            }
            case 0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef {
                result := 1
            }
            default { result := mul(uUNIT, 47) }
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig { line_length: 80, ..Default::default() });
    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn yul_variable_lists_that_exceed_the_line_are_broken() {
    let source = r#"contract C {
    function f() external {
        assembly {
            let firstVariableName, secondVariableName, thirdVariableName, last := g(1)
            firstVariableName, secondVariableName, thirdVariableName, lastVariable := g(1)
            let firstVariableName, secondVariableName, thirdVariableName, lastVariable
            let a, // after a
            b := g(1)
            let a /* after a */, b,
            // before c
            c := g(1)
            a, // after a
            b := g(1)
            let a, /* before b */ b := g(1)
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        assembly {
            let firstVariableName,
                secondVariableName,
                thirdVariableName,
                last := g(1)
            firstVariableName,
                secondVariableName,
                thirdVariableName,
                lastVariable := g(1)
            let firstVariableName,
                secondVariableName,
                thirdVariableName,
                lastVariable
            let a, // after a
                b := g(1)
            let a /* after a */,
                b,
                // before c
                c := g(1)
            a, // after a
                b := g(1)
            let a, /* before b */ b := g(1)
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig { line_length: 80, ..Default::default() });
    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn bodies_that_do_not_fit_behind_the_condition_get_braces() {
    // The line of the brace before the first statement has less space left than its own line.
    let header = |name: &str| {
        format!(
            r#"    function {name}(
        uint256 amount,
        uint256 executionFee,
        uint256 signatureDeadline,
        address recipient
    ) private view {{
"#
        )
    };
    let (f, g, h) = (header("f"), header("g"), header("h"));
    let source = format!(
        r#"contract C {{
{f}        if (block.timestamp > submitterData.signatureDeadline) revert SignatureExpired();
    }}

{g}        while (block.timestamp > submitterData.signatureDeadline) submitSignature();
    }}

{h}        if (block.timestamp > submitterData.signatureDeadline) revert Expired();
    }}
}}
"#
    );
    let expected = format!(
        r#"contract C {{
{f}        if (block.timestamp > submitterData.signatureDeadline) {{
            revert SignatureExpired();
        }}
    }}

{g}        while (block.timestamp > submitterData.signatureDeadline) {{
            submitSignature();
        }}
    }}

{h}        if (block.timestamp > submitterData.signatureDeadline) revert Expired();
    }}
}}
"#
    );
    let config = Arc::new(FormatterConfig { line_length: 80, ..Default::default() });
    let path = Path::new("test.sol");
    assert_eq!(format(&source, path, config), expected);

    // Parentheses have no inner padding, even with `bracket_spacing`.
    let source = r#"contract C {
    function f() external {
        a = 1;
        if (project.owner != msg.sender || !projects.isCurrentAcceptable(projectId, projectRevision, projectCommitment)) revert Unauthorized();
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        a = 1;
        if (project.owner != msg.sender || !projects.isCurrentAcceptable(projectId, projectRevision, projectCommitment))
        {
            revert Unauthorized();
        }
    }
}
"#;
    let config = Arc::new(FormatterConfig { bracket_spacing: true, ..Default::default() });
    assert_eq!(format(source, path, config), expected);
}

#[test]
fn statements_split_by_a_directive_are_copied() {
    let source = r#"contract C {
    function f() external {
        target.call{value: 1}(  // forgefmt: disable-line
            a, b
        );
        emit   A.B( // forgefmt: disable-line
            a,
            b
        );
        a = b
            // forgefmt: disable-next-line
            +   c   + d
            + e;
        string memory s = "a"   "b" // forgefmt: disable-line
            "c";
        delete   // forgefmt: disable-line
            a[1];
        a = b[c:d   // forgefmt: disable-line
        ];
        (a,
        b) =   g(); // forgefmt: disable-line
        break   // forgefmt: disable-line
        ;
        revert   // forgefmt: disable-line
            E(1);
        return
            a   + 1; // forgefmt: disable-line
        a.b{value:   1} // forgefmt: disable-line
            (a);
        uint256 v = // c
            a   + 1; // forgefmt: disable-line
        a.b(). /* c */ // forgefmt: disable-line
            c();
        a = !   // forgefmt: disable-line
            b;
        a = (b
            +   c); // forgefmt: disable-line
        a++   // forgefmt: disable-line
        ;
        a =
            // forgefmt: disable-start
            b   + c
            // forgefmt: disable-end
            + d;
        uint256 v = a.b(
            c, d
        )   ; // forgefmt: disable-line
        a = /* c
        d */ b
            +   c; // forgefmt: disable-line
        a = b[c   + 1 // forgefmt: disable-line
        ];
        a = (b   & c | (d[2] / (2 ** 61) // forgefmt: disable-line
            ));
        a = b   ? g(c, d) : g( // forgefmt: disable-line
            e, d);
        a = g(b,
            c   )   [   d ]; // forgefmt: disable-line
        g   ( // forgefmt: disable-line
            {a: b});
        a = type(A   // forgefmt: disable-line
        ).max;
        a = b   + g(c, // forgefmt: disable-line
            d);
        a = g(b, c
        )   +   d; // forgefmt: disable-line
        g(
            a[b   // forgefmt: disable-line
            ]
        );
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn statement_heads_split_by_a_directive_are_copied() {
    let source = r#"contract C {
    function f() external {
        for (uint256   i; i < 3; // forgefmt: disable-line
            i++) {
            a = 1;
        }
        for (uint256 i; i < 3; i++
        ) {   // forgefmt: disable-line
            a = 1;
        }
        while (a   > 1 // forgefmt: disable-line
            && b) {
            a = 1;
        }
        while (a
        ) {   // forgefmt: disable-line
            a = 1;
        }
        if (a   > 1 // forgefmt: disable-line
            && b) {
            a = 1;
        } else if (a   > 2 // forgefmt: disable-line
            && b) {
            a = 1;
        }
        if (a) // forgefmt: disable-line
        // c
        {
            a = 1;
        }
        do {
            a = 1;
        } while (a   > 1 // forgefmt: disable-line
            && b);
        do a(  1); // forgefmt: disable-line
        while (b);
        try a.b{value:   1}( // forgefmt: disable-line
            1) returns (uint256   a) {
            a = 1;
        } catch Error(string   memory // forgefmt: disable-line
            a) {
            a = 1;
        } catch   (bytes memory) { // forgefmt: disable-line
            a = 1;
        }
        try a.b() {
            a = 1;
        }
        catch   { b(); } // forgefmt: disable-line
        assembly   // forgefmt: disable-line
        ("memory-safe") {
            a := 1
        }
        if (a) unchecked   { // forgefmt: disable-line
            a = 1;
        }
        for (uint256 i; i < 3; i++) // forgefmt: disable-line
        {
            // forgefmt: disable-next-line
            a   = 1;
            a = 1;
        }
        if (a) b(  1); // forgefmt: disable-line
        else c(1);
        if (a) // c
            b(  1); // forgefmt: disable-line
        if (a) {
            b(1);
        } else // c
            b(  1); // forgefmt: disable-line
        try a.b() {} catch   { // forgefmt: disable-line
        }
        unchecked   { // forgefmt: disable-line
            /* c */ b(  1); // forgefmt: disable-line
        }
        for (;;) // forgefmt: disable-line
            b(  1); // forgefmt: disable-line
        if(a) // forgefmt: disable-line
        {
            a = 1;
        }
        if (a) {
            a = 1;
        } else if(b) // forgefmt: disable-line
        {
            a = 1;
        }
        while(a) // forgefmt: disable-line
        {
            a = 1;
        }
        if   // forgefmt: disable-line
        (a) {
            a = 1;
        }
        if (a   != address( // forgefmt: disable-line
            0)) {
            a = 1;
        }
        do {
            a = 1;
        } while   (b) // forgefmt: disable-line
        ;
        try a.b() {
            a = 1;
        } catch   // forgefmt: disable-line
        {
            a = 1;
        }
        if (a) return
            // forgefmt: disable-next-line
            ;   else revert();
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn function_headers_split_by_a_directive_are_copied() {
    let source = r#"contract C {
    function f(uint256   a) // forgefmt: disable-line
        external   view
    {
        a = 1;
    }

    function f(uint256 a)
        internal   view // forgefmt: disable-line
        returns   (uint256)
    {
        a = 1;
    }

    function f() external onlyRole(A,  B // forgefmt: disable-line
    ) {
        a = 1;
    }

    function f()
        public
        // forgefmt: disable-next-line
        override(A,   B)
        view
    {
        a = 1;
    }

    constructor()
        ERC20( // forgefmt: disable-line
            "a",   "b") {
        a = 1;
    }

    function f(uint256   a) external view // forgefmt: disable-line
    {
        a = 1;
    }

    function f(uint256 a) external
    {   // forgefmt: disable-line
        a = 1;
    }

    function f() external returns (uint256   a) // forgefmt: disable-line
    {
        // forgefmt: disable-next-line
        a   = 1;
        a = 1;
    }

    modifier m   { // forgefmt: disable-line
        _;
    }

    modifier m()
        virtual   { // forgefmt: disable-line
        _;
    }

    function f() external   // forgefmt: disable-line
    ;
}
"#;
    assert_formatted(source, source);
}

#[test]
fn declarations_split_by_a_directive_are_copied() {
    let source = r#"pragma solidity
    >=0.8.0   <0.9.0; // forgefmt: disable-line

import {A,   // forgefmt: disable-line
    B} from   "a.sol";

import {
    A,
    B } from   "a.sol"; // forgefmt: disable-line

using {a,   b} // forgefmt: disable-line
    for   T global;

type T // forgefmt: disable-line
    is   uint256;

uint256 constant   X = // forgefmt: disable-line
    1   + 2;

enum
E { B,   C } // forgefmt: disable-line

struct
S { uint256   a; } // forgefmt: disable-line

enum E {
    A,
    B
    , // forgefmt: disable-line
    C
}

struct S {
    uint256 a;
    uint256   b; } // forgefmt: disable-line

event A(uint256   a, // forgefmt: disable-line
    uint256 b
);

struct S {
    uint256   a; // forgefmt: disable-line
}

contract C {
    uint256   public // forgefmt: disable-line
        a;
    mapping(address => uint256)
        internal   b; // forgefmt: disable-line
    uint256 a =
        1   + 2; // forgefmt: disable-line
}

contract C is   A, // forgefmt: disable-line
    B(1) {
    uint256 a;
}

contract C
    is A,   B // forgefmt: disable-line
{
    uint256 a;
}

abstract   contract // forgefmt: disable-line
    C {
    uint256 a;
}
"#;
    assert_formatted(source, source);
}

#[test]
fn yul_split_by_a_directive_is_copied() {
    let source = r#"contract C {
    function f() external {
        assembly {
            if   lt(a, 1) { // forgefmt: disable-line
                a := 1
            }
        }
        assembly {
            for   { } 1 // forgefmt: disable-line
            { } {
                a := 1
            }
        }
        assembly {
            switch   a // forgefmt: disable-line
            case   1 { // forgefmt: disable-line
                a := 1
            }
            default   { b() } // forgefmt: disable-line
        }
        assembly {
            function   f() // forgefmt: disable-line
                -> r {
                a := 1
            }
        }
        assembly {
            let   a // forgefmt: disable-line
            := 1
        }
        assembly {
            let a,
            b := c(  ) // forgefmt: disable-line
        }
        assembly {
            pop(add(b,
                1)   ) // forgefmt: disable-line
        }
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn braces_on_disabled_lines_are_printed_once() {
    let source = r#"contract C {
    function f() external {
        if (a) {
            b(
        c); } // forgefmt: disable-line
        if (a) {
            if (b) {
                b(1);
            c(  2); } } // forgefmt: disable-line
        unchecked {
            {
                b(1);
            c(  2); } } // forgefmt: disable-line
        unchecked {
            b(1);
        }
        uint256   b // forgefmt: disable-line
            = 1;
        try a.b() {
            a = 1;
            a(  1); } catch { // forgefmt: disable-line
            a = 1;
            a(  1); } // forgefmt: disable-line
        try a.b() { // forgefmt: disable-line
            /* c */ b(  1); } catch { // forgefmt: disable-line
            b(1);
        }
        for (uint256 i; i < 3; i++) {
            b(1);
            continue   ; } // forgefmt: disable-line
        assembly {
            if a {
                b()
            c(  ) } } // forgefmt: disable-line
        assembly {
            for {} 1 {} {
                b()
                c(  )   c(  ) // forgefmt: disable-line
            }   // forgefmt: disable-line
        }
    }
}

contract C {
    function f() external {
        a = 1;
    b(  ); } // forgefmt: disable-line

    modifier m() {
        _   ; } // forgefmt: disable-line
}

struct S {
    uint256 a;
    uint256   b; } // forgefmt: disable-line
"#;
    assert_formatted(source, source);
}

#[test]
fn code_beside_a_brace_stays_on_its_disabled_line() {
    let source = r#"contract C {
    function f() external {
        if (a) {
            b(1);
        }   b(  2); // forgefmt: disable-line
        for (uint256 i; i < 3; i++) {
            b(1);
        } /* c */ b(  2); // forgefmt: disable-line
        if (a) {
            a = 1;
        } /* c */ else   b(  1); // forgefmt: disable-line
        {
            a = 1;
        } while   (b) { // forgefmt: disable-line
            a = 1;
        }
    }
}

contract C {
    function f() external {
        a = 1;
    }   function g(  ) external { // forgefmt: disable-line
        a = 1;
    }

    function f() external {
        a = 1;
    }   uint256   b; // forgefmt: disable-line
}

contract C {
    uint256 a;
} contract   D { } // forgefmt: disable-line

contract A {
    uint256 a;
} /* c */   contract   B { // forgefmt: disable-line
    uint256 b;
}

contract   C { uint256   a; } // forgefmt: disable-line

contract   D { uint256   a; } // forgefmt: disable-line
"#;
    assert_formatted(source, source);
}

#[test]
fn disabled_list_items_keep_their_lines() {
    let source = r#"contract C {
    function f() external {
        g(
            a,
            // forgefmt: disable-start
            b   + 1,
            // forgefmt: disable-end
            c
        );
        g(
            a,
            b   + 1, // forgefmt: disable-line
            c
        );
        a = g(
            a,
            c(1,
              2)   // forgefmt: disable-line
        );
        g({
            a: 1,
            b:   2, // forgefmt: disable-line
            c: 3
        });
        uint256[2] memory d = [
            a,
            b   + 1 // forgefmt: disable-line
        ];
        (
            a,
            b.c   ( ), // forgefmt: disable-line
            c
        ) = h();
        g(
            a
            ,   // forgefmt: disable-line
            b
        );
        (
            ,
            b   , // forgefmt: disable-line
            c
        ) = g();
        g(
            a, // forgefmt: disable-line
            b
        )   ; // forgefmt: disable-line
    }
}

contract C {
    function f(
        uint256 a,
        /* c */ uint256   b, // forgefmt: disable-line
        uint256 c
    )
        external;
}

contract C {
    event ExpressGasAdded(
        bytes32 indexed txHash, uint256 indexed logIndex, address gasToken, uint256 gasFeeAmount, address refundAddress
    ); // forgefmt: disable-line

    function f() external {
        LibRichErrors.rrevert(
            LibExchangeRichErrors.TransactionError(
                LibExchangeRichErrors.TransactionErrorCodes.EXPIRED, transactionHash
            ) // forgefmt: disable-line
        );
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn disabled_lines_keep_their_spaces() {
    let source = r#"contract C {
    event   E   (   uint256   a   ,   // forgefmt: disable-line
        uint256   b   )   ;   // forgefmt: disable-line
    error   E   (   )   ;   // forgefmt: disable-line
    event   F( // forgefmt: disable-line
        uint256 a
    )   anonymous   ; // forgefmt: disable-line
    mapping(
        // forgefmt: disable-next-line
        address   =>   bool   )   a   ;
    uint256[2] b = [
        // forgefmt: disable-next-line
        c   ,   d   ]   ;

    struct S {
        uint256 a;
    }   // forgefmt: disable-line

    function f() external {
        {   // forgefmt: disable-line
            a = 1;
        }   // forgefmt: disable-line
        {   a = 1;   { // forgefmt: disable-line
                b(1);
            }
        }
        a   =   g(   // forgefmt: disable-line
            b
        );
        (a, b)   =   g(   // forgefmt: disable-line
            c
        );
        g({
            a: 1
        }   )   ; // forgefmt: disable-line
    }
}   // forgefmt: disable-line
"#;
    assert_formatted(source, source);
}

#[test]
fn comments_beside_disabled_code_stay_there() {
    let source = r#"contract   C {// forgefmt: disable-line
    struct   S {// forgefmt: disable-line
        uint256   a;// forgefmt: disable-line
        uint256 b;
    }

    function   f() external {// forgefmt: disable-line
        a(  1);// forgefmt: disable-line
        if (a   ) {// forgefmt: disable-line
            b(1);
        } else   {// forgefmt: disable-line
            c(1);
        }
        g(   a,// forgefmt: disable-line
            b
        );
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn whitespace_behind_disabled_code_is_ignored() {
    let expected = r#"// forgefmt: disable-next-line
uint256   constant A = 1;
uint256 constant B = 1;

struct S {
    // forgefmt: disable-next-line
    uint256   a;
    uint256 b;
}

enum E {
    // forgefmt: disable-next-line
    A   ,
    B
}

contract C {
    // forgefmt: disable-next-line
    uint256   a;
    uint256 b;

    function f() external {
        // forgefmt: disable-next-line
        a   = 1;
        b = 1;
        // forgefmt: disable-next-line
        if (a   > 0) { b = 1; }
        unchecked {
        a   = 1; // forgefmt: disable-line
        }
        do {
            b = 1;
            // forgefmt: disable-next-line
        } while (a > 0);
        assembly {
            // forgefmt: disable-next-line
            a   := 1
            b := 1
        a   := 1 // forgefmt: disable-line
        }
        // forgefmt: disable-next-line
        a   = 1;
    }

    // forgefmt: disable-next-line
    uint256   c;
}
"#;
    let config = Arc::new(FormatterConfig::default());
    for line_break in ["\n", " \n", "\t \n", " \r\n"] {
        let source = expected.replace('\n', line_break);
        let formatted = format(&source, Path::new("test.sol"), config.clone());
        // A disabled comment keeps the whitespace behind it.
        let lines = formatted.lines().map(str::trim_end).collect::<Vec<_>>();
        assert_eq!(lines, expected.lines().collect::<Vec<_>>());
    }
}

#[test]
fn comments_at_a_line_start_stay_there_beside_disabled_statements() {
    let source = r#"contract C {
    function f() external {
        a(  1); // forgefmt: disable-line
        /* b */ // after b
        b(1);
        a(1); // after a
        /* b */ // forgefmt: disable-next-item
        b(  1);
        a(  1); // forgefmt: disable-line
        /* b */ /* c */ // forgefmt: disable-line
        b(  1);
        a(1);
        /* b */ // forgefmt: disable-next-item
        b(  1);
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn partly_disabled_expressions_stay_beside_or_below_the_keyword() {
    let source = r#"contract C {
    function f() external {
        a =
            g(
                b,
                c   + 1 // forgefmt: disable-line
            );
        a = g(
            b,
            c   + 1 // forgefmt: disable-line
        );
        uint256 d =
            g(
                b,
                c   + 1 // forgefmt: disable-line
            );
        return
            g(
                b,
                c   + 1 // forgefmt: disable-line
            );
        return g(
            b,
            c   + 1 // forgefmt: disable-line
        );
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn first_statement_behind_a_disabled_head_has_a_whole_line() {
    let source = r#"contract C {
    // forgefmt: disable-next-line
    function f(Bytes32.Builder memory self, uint256 offset) internal pure returns (int24 element) {
        bytes32 elementBytes = (self._data >> offset) & MASK_03;
    }

    // forgefmt: disable-next-line
    function f(uint256 _executionGas) internal pure returns (bytes memory) {
        if (_executionGas > type(uint128).max) revert InvalidSize(type(uint128).max, _executionGas);
    }

    function g() external {
        // forgefmt: disable-next-line
        while (indexOfTheItem < numberOfAllTheItems && indexOfTheItem != otherIndexOfTheItem + 1) {
            if (_executionGas > type(uint128).max) revert InvalidSize(type(uint128).max, _executionGas);
        }
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn blank_lines_beside_disabled_lines_are_kept() {
    let source = r#"import   "a.sol"; // forgefmt: disable-line

contract   A {} // forgefmt: disable-line

contract B {
    uint256 a; // forgefmt: disable-line

    uint256   b; // forgefmt: disable-line

    modifier m() {
        _;
    } // forgefmt: disable-line

    function   f() external { // forgefmt: disable-line
        a(1);

        a(  2); // forgefmt: disable-line

        a(3);
        a(  4); // forgefmt: disable-line
        a(5);

        if (b) {
            a(6);
        } // forgefmt: disable-line

        a(7);
    }

    // forgefmt: disable-next-line
    function   g(
        uint256 a
    )
        external
    {
        a(1);
    }

    enum E {
        A,
        B
    } // forgefmt: disable-line

    // forgefmt: disable-start
    uint256   c;

    uint256   d;
    // forgefmt: disable-end

    uint256 e;
}
"#;
    assert_formatted(source, source);
}

#[test]
fn disabled_items_behind_blank_lines_are_copied() {
    let source = r#"contract C {


    constructor(  ) { // forgefmt: disable-line
        a(  1);
    }


    // forgefmt: disable-next-line
    function   f() external {
        a(  1);
    }
}

contract D {


    fallback(  ) external { // forgefmt: disable-line
        a(  1);
    }
}

contract E {


    modifier   m { // forgefmt: disable-line
        _;
    }
}
"#;
    let expected = r#"contract C {
    constructor(  ) { // forgefmt: disable-line
        a(1);
    }

    // forgefmt: disable-next-line
    function   f() external {
        a(1);
    }
}

contract D {
    fallback(  ) external { // forgefmt: disable-line
        a(1);
    }
}

contract E {
    modifier   m { // forgefmt: disable-line
        _;
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn code_beside_disabled_lines_is_formatted() {
    let source = r#"contract A {}
contract   B {} // forgefmt: disable-line

contract C {
    function f() external {
        if (a) {
            a = 1;
        }
        else   // forgefmt: disable-line
            b(1);
        if(a) // forgefmt: disable-line
            b(  1);
        if (a) return
            ; // forgefmt: disable-line
        else b(  1);
        if (a) {
            b(  1);
        }

        else   { // forgefmt: disable-line
            b(  1);
        }
        g(
            a
        // forgefmt: disable-next-line
        )   ;
        assembly {
            a := add   ( // forgefmt: disable-line
                b, 1)
        }
        assembly { b()
            c(  ) } // forgefmt: disable-line
        {
            b(  1);
        // forgefmt: disable-next-item
        } // c
        b(  1);
        b(  1);
    }
}
"#;
    let expected = r#"contract A {}

contract   B {} // forgefmt: disable-line

contract C {
    function f() external {
        if (a) {
            a = 1;
        }
        else   // forgefmt: disable-line
        {
            b(1);
        }
        if(a) // forgefmt: disable-line
        {
            b(1);
        }
        if (a) {
            return
            ; // forgefmt: disable-line
        } else {
            b(1);
        }
        if (a) {
            b(1);
        }
        else   { // forgefmt: disable-line
            b(1);
        }
        g(
            a
            // forgefmt: disable-next-line
        )   ;
        assembly {
            a := add   ( // forgefmt: disable-line
                b,
                1
            )
        }
        assembly {
            b()
            c(  ) } // forgefmt: disable-line
        {
            b(1);
            // forgefmt: disable-next-item
        } // c
        b(  1);
        b(1);
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn comments_between_for_clauses_stay_in_place() {
    let source = r#"contract C {
    function f() external {
        for (
            uint256 i = 0;
            // own line
            i < 10;
            // own line
            ++i
        ) {
            g();
        }
        for (
            uint256 i = 0; // init
            i < 10; // condition
            ++i
        ) {
            g();
        }
        for (uint256 i = 0; /* a */ i < 10; /* b */ ++i) {
            g();
        }
    }
}
"#;
    assert_formatted(source, source);
}

#[test]
fn comments_in_import_and_using_lists_stay_in_place() {
    let source = r#"import {
    // first
    A,
    B, // trailing b
    // third
    C as D,
    /* mixed */ E
    // last
} from "x.sol";
import {
    // only
    A
} from "y.sol";
import { B, /* in */ A } from "z.sol";

using { // opening
    // first
    a,
    L.b, // trailing b
    // third
    c as +
    // last
} for T global;
using {L.b /* one
two */, c} for T;
"#;
    let expected = r#"import {
    // first
    A,
    B, // trailing b
    // third
    C as D,
    /* mixed */ E
    // last
} from "x.sol";
import {
    // only
    A
} from "y.sol";
import {B, /* in */ A} from "z.sol";

using { // opening
    // first
    a,
    L.b, // trailing b
    // third
    c as +
    // last
} for T global;
using {
    L.b /* one
        two */,
    c
} for T;
"#;
    assert_formatted(source, expected);

    // Sorting would move the names away from their comments.
    let config = Arc::new(FormatterConfig { sort_imports: true, ..Default::default() });
    let source = r#"import {C, B, A} from "a.sol";
import {
    C, // c
    // about b
    B,
    A
} from "b.sol";
"#;
    let expected = r#"import {A, B, C} from "a.sol";
import {
    C, // c
    // about b
    B,
    A
} from "b.sol";
"#;
    assert_eq!(format(source, Path::new("test.sol"), config), expected);
}

#[test]
fn comments_behind_multiline_ones_stay_on_their_line() {
    let source = r#"contract C {
    uint256 a = 1; /* detail
    more */
    uint256 b = 1; /* detail
    more */ // after b
    uint256 c = 1 /* detail
    more */; // after c

    function f() external {
        uint256 a = 1; /* detail
        more */
        uint256 b = 1; /* detail
        more */ // after b
        c = 1 /* detail
        more */; // after c
    }
}
"#;
    let expected = r#"contract C {
    uint256 a = 1; /* detail
                   more */
    uint256 b = 1; /* detail
                   more */ // after b
    uint256 c = 1; /* detail
                   more */ // after c

    function f() external {
        uint256 a = 1; /* detail
                       more */
        uint256 b = 1; /* detail
                       more */ // after b
        c = 1; /* detail
               more */ // after c
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn multiline_comments_break_the_line_they_are_on() {
    let source = r#"contract C {
    function f() external {
        first = second.third /* detail
        more */ .fourth;
        first = second.third() /* detail
        more */ .fourth();
        (first, second) = (third, /* detail
        more */ fourth);
        assembly {
            if a { /* detail
            more */ b() }
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        first = second.third /* detail
                             more */
            .fourth;
        first = second.third() /* detail
                               more */
            .fourth();
        (first, second) = (
            third, /* detail
                   more */
            fourth
        );
        assembly {
            if a {
                /* detail
                more */
                b()
            }
        }
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn multiline_comments_do_not_break_the_item_before_them() {
    let source = r#"contract C {
    function f() external {
        if ((a) || (b) /* c
            d */ ) {
            c();
        }
        if (a(b, c)) /* c
            d */ d = e;
        a = b(c(d), e(f(g)) /* c
            d */ );
        (uint256 a,, /* c
            d */ bytes memory b) = c.d();
        (bool a, bytes memory b /* c
            d */ ) = c.call{value: d}("");
        a = [b + c /* d */ /* e
            f */ , g];
        a{value: b}( /* c
            d */ e);
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        if (
            (a) || (b) /* c
                       d */
        ) {
            c();
        }
        if (
            a(b, c) /* c
                    d */
        ) {
            d = e;
        }
        a = b(
            c(d),
            e(f(g)) /* c
                    d */
        );
        (
            uint256 a,, /* c
                        d */
            bytes memory b
        ) = c.d();
        (
            bool a,
            bytes memory b /* c
                           d */
        ) = c.call{value: d}("");
        a = [
            b + c /* d */ /* e
                          f */,
            g
        ];
        a{value: b}( /* c
                     d */
            e
        );
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn blank_lines_inside_yul_statements_are_dropped() {
    let source = r#"contract C {
    function f() external {
        assembly {
            switch

            a
            case

            0

            { b() }
            default

            { b() }
            if

            a

            {

                b()
            }
            let c :=

                b(a)
            for

            {}

            a

            {}

            { b() }
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        assembly {
            switch a
            case 0 { b() }
            default { b() }
            if a {
                b()
            }
            let c := b(a)
            for {} a {} { b() }
        }
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn blank_lines_inside_statements_are_dropped() {
    let source = r#"error E

(uint256 a);

contract C is

    A,

    B

{
    using L for

        uint256;
    mapping

    (address => uint256) m;

    struct S

    {
        uint256

        a;
    }

    function f

    (uint256 a)

        public

        returns (uint256)

    {
        a = "b"

        "c";
        unchecked

        {
            a = 1;
        }
        b = new

            uint256[](3);
        do

        {
            c();
        }

        while

        (a > 0);
        if

        (a > 0) c();

        else

        d();
        try

        this.f(1)

        returns (uint256)

        {
            c();
        } catch

        Error

        (string memory)

        {
            c();
        }
        x[a] =

            keccak256(

                abi.encode(someLongArgument, anotherLongArgument, a)

            );
        assembly

        {
            c := 1
        }
        return hex"00"

            hex"11"

            hex"22";
    }
}
"#;
    let expected = r#"error E(uint256 a);

contract C is A, B {
    using L for uint256;
    mapping(address => uint256) m;

    struct S {
        uint256 a;
    }

    function f(uint256 a) public returns (uint256) {
        a = "b" "c";
        unchecked {
            a = 1;
        }
        b = new uint256[](3);
        do {
            c();
        } while (a > 0);
        if (a > 0) c();
        else d();
        try this.f(1) returns (uint256) {
            c();
        } catch Error(string memory) {
            c();
        }
        x[a] = keccak256(abi.encode(someLongArgument, anotherLongArgument, a));
        assembly {
            c := 1
        }
        return hex"00" hex"11" hex"22";
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn nested_statements_are_idempotent_with_any_line_length() {
    let source = r#"contract C {
    function f() external {
        if (foo(aaaaaaa, bbbbbbbbb, ccccccccc)) x(1);
        else x(2);
        if (a == 1) if (foo(aaaaaaa, bbbbbbbbb, ccccccccc)) { x(1); } else { x(2); }
        if (a == 1) { if (foo(aaaaaaa, bbbbbbbbb, ccccccccc)) x(1); else x(2); }
        while (a == 1) if (foo(aaaaaaa, bbbbbbbbb, ccccccccc)) { x(1); }
        for (;;) if (foo(aaaaaaa, bbbbbbbbb, ccccccccc)) { x(1); } else { x(2); }
        if (a == 1) while (foo(aaaaaaa, bbbbbbbbb, ccccccccc)) { x(1); }
        assembly {
            for {} lt(i, n) { i := add(i, 1) } {
                a()
                b()
            }
            for { let i := 0 } lt(i, n) { i := add(i, 1) } { a() }
            for { let i := 0 let j := 1 } lt(i, n) { i := add(i, 1) } { a() }
            for { let i := mload(0x40) } lt(i, n) { i := add(i, 0x20) } { mstore(i, 0) }
            for { let i := 0 } lt(i, n) { i := add(i, 1) } {}
            for {} 1 {} { if lt(a, b) { break } } // c
        }
    }
}
"#;
    for line_length in 40..=100 {
        let config = FormatterConfig { line_length, ..Default::default() };
        // This also checks the next run.
        let formatted = format(source, Path::new("test.sol"), Arc::new(config));
        assert_eof(&formatted);
    }
}

#[test]
fn touching_code_stays_on_its_disabled_line() {
    let source = r"contract C {
    uint256[]a;uint256[2]b; // forgefmt: disable-line
    uint256   c;

    enum D{E,F} // forgefmt: disable-line

    enum G{
        H,I} // forgefmt: disable-line

    struct J{uint256 k;
        uint256 l;uint256 m; // forgefmt: disable-line
        uint256   n;}

    function f()public{a();
        b();c(); // forgefmt: disable-line
        if(a){b();
        c();}else{d();e();} // forgefmt: disable-line
        g(a,b,(// forgefmt: disable-line
            c  ));
    }function g()public{ // forgefmt: disable-line
        a  ();
    }
}
";
    let expected = r"contract C {
    uint256[]a;uint256[2]b; // forgefmt: disable-line
    uint256 c;

    enum D{E,F} // forgefmt: disable-line

    enum G {
        H,I} // forgefmt: disable-line

    struct J {
        uint256 k;
        uint256 l;uint256 m; // forgefmt: disable-line
        uint256 n;
    }

    function f() public {
        a();
        b();c(); // forgefmt: disable-line
        if (a) {
            b();
        c();}else{d();e();} // forgefmt: disable-line
        g(a,b,(// forgefmt: disable-line
                c
            )
        );
    }function g()public{ // forgefmt: disable-line
        a();
    }
}
";
    assert_formatted(source, expected);
}

#[test]
fn touching_yul_statements_stay_on_their_disabled_line() {
    let source = r"contract C {
    function f() public {
        assembly { a
        () b // forgefmt: disable-line
        ()   c() }
        assembly{let
        a:=b let // forgefmt: disable-line
        c  := d if a{b()c()}}
    }
}
";
    let expected = r"contract C {
    function f() public {
        assembly {
            a
        () b // forgefmt: disable-line
        ()
            c()
        }
        assembly {
            let
        a:=b let // forgefmt: disable-line
        c  := d
            if a {
                b()
                c()
            }
        }
    }
}
";
    assert_formatted(source, expected);
}

#[test]
fn disabled_first_statements_are_indented() {
    let source = r"contract C {
    function f() public {
        if (a) {
            b();
        } else  {
        c(  ); // forgefmt: disable-line
        }
        do {
        c(  ); // forgefmt: disable-line
        } while (a);
    }
}
";
    let expected = r"contract C {
    function f() public {
        if (a) {
            b();
        } else {
            c(  ); // forgefmt: disable-line
        }
        do {
            c(  ); // forgefmt: disable-line
        } while (a);
    }
}
";
    assert_formatted(source, expected);
}

#[test]
fn sorted_imports_may_end_the_file() {
    let config = Arc::new(FormatterConfig { sort_imports: true, ..Default::default() });
    for end in ["", "\n"] {
        let source = format!("import \"b.sol\";\nimport \"a.sol\";{end}");
        let formatted = format(&source, Path::new("test.sol"), config.clone());
        assert_eq!(formatted, "import \"a.sol\";\nimport \"b.sol\";\n");
    }
}

#[test]
fn comments_behind_disabled_semicolons_keep_their_spaces() {
    let source = r"contract C {
    event A(
        uint256   a
    );  /* a */ // forgefmt: disable-line
    error B(
        uint256   b
        // forgefmt: disable-next-line
    ); /* b */ /* c */
    mapping(address => uint256 /* d */
        // forgefmt: disable-next-line
        ) internal e; /* f */
}
";
    let expected = r"contract C {
    event A(uint256 a
    );  /* a */ // forgefmt: disable-line
    error B(
        uint256 b
        // forgefmt: disable-next-line
    ); /* b */ /* c */
    mapping(address => uint256 /* d */
        // forgefmt: disable-next-line
        ) internal e; /* f */
}
";
    assert_formatted(source, expected);
}

#[test]
fn tuples_with_disabled_omitted_items_are_copied() {
    let source = r"contract C {
    function f() public {
        (, , ,// forgefmt: disable-line
            uint256   a, , ) = g();
        (, uint8[] memory b // forgefmt: disable-line
        ) = g();
        (
            c,
            , ,   d // forgefmt: disable-line
        ) = g();
        (
            e  ,
            f,  g // forgefmt: disable-line
        ) = g();
    }
}
";
    let expected = r"contract C {
    function f() public {
        (, , ,// forgefmt: disable-line
            uint256   a, , ) = g();
        (, uint8[] memory b // forgefmt: disable-line
        ) = g();
        (
            c,
            , ,   d // forgefmt: disable-line
        ) = g();
        (
            e,
            f,  g // forgefmt: disable-line
        ) = g();
    }
}
";
    assert_formatted(source, expected);
}

#[test]
fn empty_bodies_stay_on_their_disabled_line() {
    let config = FormatterConfig { bracket_spacing: true, ..Default::default() };
    let source = r"contract A{
} // forgefmt: disable-line

interface B{   } // forgefmt: disable-line

library C {
    // forgefmt: disable-next-line
    }

contract D {
    function f() public {} // forgefmt: disable-line
    function g() public {
    } // forgefmt: disable-line
    function h() public {
        unchecked {
        } // forgefmt: disable-line
        if (a) {
        } else {   } // forgefmt: disable-line
        assembly {
        } // forgefmt: disable-line
    }
}
";
    let expected = r"contract A {
} // forgefmt: disable-line

interface B{   } // forgefmt: disable-line

library C {
    // forgefmt: disable-next-line
    }

contract D {
    function f() public {} // forgefmt: disable-line
    function g() public {
    } // forgefmt: disable-line

    function h() public {
        unchecked {
        } // forgefmt: disable-line
        if (a) {
        } else {   } // forgefmt: disable-line
        assembly {
        } // forgefmt: disable-line
    }
}
";
    assert_formatted_with(config, source, expected);
}

#[test]
fn contract_new_lines_keep_disabled_braces() {
    let config = FormatterConfig { contract_new_lines: true, ..Default::default() };
    let source = r"contract A { // forgefmt: disable-line
    uint256   a;
    // last comment
}

contract B {
    uint256   b;
} // forgefmt: disable-line

contract C {   uint256   c; // forgefmt: disable-line
    uint256   d;
    // forgefmt: disable-next-line
    }

contract D { // comment
    uint256   e; // last comment
}
";
    let expected = r"contract A { // forgefmt: disable-line

    uint256 a;
    // last comment

}

contract B {

    uint256 b;
} // forgefmt: disable-line

contract C {   uint256   c; // forgefmt: disable-line
    uint256 d;
    // forgefmt: disable-next-line
    }

contract D {

    // comment
    uint256 e; // last comment

}
";
    assert_formatted_with(config, source, expected);
}

#[test]
fn disabled_imports_are_not_sorted() {
    let config = FormatterConfig { sort_imports: true, ..Default::default() };
    let source = r#"import {D} from "d.sol";
import {C,   B} from "c.sol";
// forgefmt: disable-next-line
import {Z,   Y} from "z.sol";
import {F} from "f.sol";
import {E} from "e.sol";
import {B,   A} from "b.sol"; // forgefmt: disable-line
import {H} from "h.sol";
import {G} from "g.sol";
"#;
    let expected = r#"import {B, C} from "c.sol";
import {D} from "d.sol";
// forgefmt: disable-next-line
import {Z,   Y} from "z.sol";
import {E} from "e.sol";
import {F} from "f.sol";
import {B,   A} from "b.sol"; // forgefmt: disable-line
import {G} from "g.sol";
import {H} from "h.sol";
"#;
    assert_formatted_with(config, source, expected);
}

#[test]
fn wrapped_comments_do_not_join_disabled_ones() {
    let config = FormatterConfig { wrap_comments: true, ..Default::default() };
    let source = r"contract C {
    function f() public {
        // forgefmt: disable-next-line
        //   a     comment
        // another comment
        a();
        if (b)
            // forgefmt: disable-next-line
            c(  ); // a comment
        // another comment
        else d();
    }
}
";
    let expected = r"contract C {
    function f() public {
        // forgefmt: disable-next-line
        //   a     comment
        // another comment
        a();
        if (b)
        // forgefmt: disable-next-line
            c(  ); // a comment
        // another comment
        else {
            d();
        }
    }
}
";
    assert_formatted_with(config, source, expected);
}

#[test]
fn partly_disabled_doc_comments_keep_their_style() {
    let config = FormatterConfig { docs_style: DocCommentStyle::Block, ..Default::default() };
    let source = r"contract C {
    // forgefmt: disable-next-line
    ///   @notice   A
    /// @dev B
    uint256 a;

    /// @notice A
    /// @dev B
    uint256 b;
}
";
    let expected = r"contract C {
    // forgefmt: disable-next-line
    ///   @notice   A
    /// @dev B
    uint256 a;

    /**
     * @notice A
     * @dev B
     */
    uint256 b;
}
";
    assert_formatted_with(config, source, expected);
}

#[test]
fn partly_disabled_blocks_keep_their_braces() {
    let config = FormatterConfig {
        single_line_statement_blocks: SingleLineBlockStyle::Single,
        ..Default::default()
    };
    let source = r"contract C {
    function f() public {
        if (a) {
            b(  );
            // forgefmt: disable-next-line
        } else {
            c();
        }
        while (a) {
            b(  );
        } c(  ); // forgefmt: disable-line
        if (a) {
            b(  ); // forgefmt: disable-line
        }
        if (a) {
            b(  );
        }
    }
}
";
    let expected = r"contract C {
    function f() public {
        if (a) {
            b();
            // forgefmt: disable-next-line
        } else {
            c();
        }
        while (a) {
            b();
        } c(  ); // forgefmt: disable-line
        if (a) {
            b(  ); // forgefmt: disable-line
        }
        if (a) b();
    }
}
";
    assert_formatted_with(config, source, expected);
}

#[test]
fn code_behind_disabled_braces_ignores_the_line_ending() {
    let config = FormatterConfig { style: IndentStyle::Tab, ..Default::default() };
    let source = r"contract C {
    function f() public {
        do {
            a();
            // forgefmt: disable-next-line
        }
        while (b);
    }
}
";
    let expected = r"contract C {
	function f() public {
		do {
			a();
			// forgefmt: disable-next-line
		} while (b);
	}
}
";
    assert_formatted_with(config, source, expected);
}

#[test]
fn block_comments_may_end_the_file() {
    for (source, expected) in [
        ("contract C {}\n/* a */", "contract C {}\n/* a */\n"),
        ("contract C {} /* a */", "contract C {} /* a */\n"),
        ("contract C {} /* a */ /* b */  ", "contract C {} /* a */ /* b */\n"),
        ("contract C {}\n\n/*\na\n*/", "contract C {}\n\n/*\na\n*/\n"),
        ("contract C {}\n\n/**\n * a\n */", "contract C {}\n\n/**\n * a\n */\n"),
        ("/* a */", "/* a */\n"),
    ] {
        assert_formatted(source, expected);
        assert_formatted(&format!("{source}\n"), expected);
    }
}

#[test]
fn one_line_doc_blocks_are_not_indented() {
    for (comment, style, expected) in [
        ("/** a */", DocCommentStyle::Preserve, "/**\n * a\n */"),
        ("/**  a  b  */", DocCommentStyle::Preserve, "/**\n * a  b\n */"),
        ("/** * a */", DocCommentStyle::Preserve, "/**\n * a\n */"),
        ("/** a */", DocCommentStyle::Line, "/// a"),
    ] {
        assert_formatted_with(
            FormatterConfig { docs_style: style, ..Default::default() },
            &format!("{comment}\ncontract C {{\n    {comment}\n    uint256 a;\n}}\n"),
            &format!(
                "{expected}\ncontract C {{\n    {}\n    uint256 a;\n}}\n",
                expected.replace('\n', "\n    ")
            ),
        );
    }
}

#[test]
fn last_comments_stay_on_one_line() {
    for source in [
        "contract C {}\n\n/* a */ // b\n",
        "contract C {}\n/* a */ /* b */ // c\n",
        "contract C {}\n/* a */ /* b */ /* c */\n",
        "/* a */ /* b */ // c\n",
    ] {
        assert_formatted(source, source);
    }
}

#[test]
fn disabled_code_may_end_the_file() {
    for (source, expected) in [
        (
            "// forgefmt: disable-next-line\ncontract  C {}  ",
            "// forgefmt: disable-next-line\ncontract  C {}\n",
        ),
        (
            "// forgefmt: disable-start\ncontract  C {}\n  ",
            "// forgefmt: disable-start\ncontract  C {}\n",
        ),
        (
            "// forgefmt: disable-start\ncontract  C {}\n\n",
            "// forgefmt: disable-start\ncontract  C {}\n",
        ),
        (
            "// forgefmt: disable-start\ncontract  C {}\n// a  \n",
            "// forgefmt: disable-start\ncontract  C {}\n// a  \n",
        ),
        (
            "contract C {}\n// forgefmt: disable-next-line\n/*  a */  ",
            "contract C {}\n// forgefmt: disable-next-line\n/*  a */\n",
        ),
    ] {
        assert_formatted(source, expected);
    }
}

#[test]
fn partly_disabled_comments_are_copied() {
    // The last line of the comment is disabled.
    let source = r"contract C {
    /*
 a
 */uint256   a; // forgefmt: disable-line

    /*
 b
 */function f()   public { // forgefmt: disable-line
        /*
 c
 */   g(  ); // forgefmt: disable-line
        /*
 d
 */if (a  ) { // forgefmt: disable-line
            g(  );
        }
    }
}
";
    let expected = r"contract C {
    /*
 a
 */uint256   a; // forgefmt: disable-line

    /*
 b
 */function f()   public { // forgefmt: disable-line
        /*
 c
 */   g(  ); // forgefmt: disable-line
        /*
 d
 */if (a  ) { // forgefmt: disable-line
            g();
        }
    }
}
";
    assert_formatted(source, expected);

    // The first one is.
    let source = r"contract C {
    // forgefmt: disable-next-line
    uint256   a;   /* a
 a */
    // forgefmt: disable-next-line
  /*  b
 b */
    uint256   b;
    // forgefmt: disable-next-line
  /*  c
 c */ uint256   c;

    function f() public {
        // forgefmt: disable-next-line
  /*  d
 d */ g(  );
        // forgefmt: disable-next-line
        g(  );/* e
 e */
        // forgefmt: disable-next-line
        if (a  ) { /* f
 f */ g(  ); }
        // forgefmt: disable-next-line
        g(a,   /* g
 g */ b  );
    }
}
";
    let expected = r"contract C {
    // forgefmt: disable-next-line
    uint256   a;   /* a
 a */
    // forgefmt: disable-next-line
  /*  b
 b */
    uint256 b;
    // forgefmt: disable-next-line
  /*  c
 c */
    uint256 c;

    function f() public {
        // forgefmt: disable-next-line
  /*  d
 d */
        g();
        // forgefmt: disable-next-line
        g(  );/* e
 e */
        // forgefmt: disable-next-line
        if (a  ) { /* f
 f */
            g();
        }
        // forgefmt: disable-next-line
        g(a,   /* g
 g */ b  );
    }
}
";
    assert_formatted(source, expected);

    // Both are.
    let source = r"contract C {
    function f() public {
        // forgefmt: disable-next-line
        if (a  ) {/* a
 a */g(  ); } // forgefmt: disable-line
    }
}
";
    assert_formatted(source, source);
}

#[test]
fn disabled_comments_keep_the_spaces_beside_them() {
    let source = r"contract C {
    struct S { uint256 a;
        /*  a */} // forgefmt: disable-line

    enum E { A
        /*  b */   } // forgefmt: disable-line

    function f() public {
        unchecked   /* c */ // forgefmt: disable-line
        { g(  ); }
        if (a) { g(  ); } else/* d */ // forgefmt: disable-line
        { g(  ); }
    }
    /*  e */} // forgefmt: disable-line
";
    let expected = r"contract C {
    struct S {
        uint256 a;
        /*  a */} // forgefmt: disable-line

    enum E {
        A
        /*  b */   } // forgefmt: disable-line

    function f() public {
        unchecked   /* c */ // forgefmt: disable-line
        {
            g();
        }
        if (a) { g(  ); } else/* d */ // forgefmt: disable-line
        {
            g();
        }
    }
    /*  e */} // forgefmt: disable-line
";
    assert_formatted(source, expected);
}

#[test]
fn disabled_lines_may_start_with_comments() {
    let source = r"contract C {
    function f() public {
        if (a) { g(  );
            /*  a */   } // forgefmt: disable-line
        if (a  )
        /*  b */   g(  ); // forgefmt: disable-line
        try this.f() { g(  ); }
        /*  c */   catch {} // forgefmt: disable-line
        try this.f() {}
            /*  d */   catch {} // forgefmt: disable-line
        return (a  , b
            /*  e */   ); // forgefmt: disable-line
    }
}
";
    let expected = r"contract C {
    function f() public {
        if (a) {
            g();
            /*  a */   } // forgefmt: disable-line
        if (a)
        /*  b */   g(  ); // forgefmt: disable-line
        try this.f() {
            g();
        }
        /*  c */   catch {} // forgefmt: disable-line
        try this.f() {}
            /*  d */   catch {} // forgefmt: disable-line
        return (
            a,
            b
            /*  e */   ); // forgefmt: disable-line
    }
}
";
    assert_formatted(source, expected);
}

#[test]
fn enabled_lines_of_copied_code_lose_trailing_spaces() {
    let expected = r"contract C {
    address constant OWNER =
            0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2; // forgefmt: disable-line

    function f() public {
        a = b
            +   c; // forgefmt: disable-line
        if (a
            &&   b) { // forgefmt: disable-line
            g();
        }
    }
}
";
    let source = expected
        .lines()
        .map(|line| if line.contains("forgefmt") { line.to_string() } else { format!("{line} \t") })
        .map(|line| line + "\n")
        .collect::<String>();
    assert_formatted(&source, expected);
}

#[test]
fn partly_disabled_comments_stay_beside_keywords() {
    let source = r"contract C {
    function f() public {
        // forgefmt: disable-next-line
        if (a  ) return;/* a
 a */else   g(  ); // forgefmt: disable-line
        // forgefmt: disable-next-line
        do   /* b
 b */ { g(  ); } while (a);
        // forgefmt: disable-next-line
        unchecked   /* c
 c */ { g(  ); }
        // forgefmt: disable-next-line
        unchecked {/* d
 d */g(  ); } // forgefmt: disable-line
        // forgefmt: disable-next-line
        try c.f(  ) {   g(  ); }/* e
 e */catch { g(  ); } // forgefmt: disable-line
    }
}
";
    let expected = r"contract C {
    function f() public {
        // forgefmt: disable-next-line
        if (a  ) return;/* a
 a */else   g(  ); // forgefmt: disable-line
        // forgefmt: disable-next-line
        do   /* b
 b */
        {
            g();
        } while (a);
        // forgefmt: disable-next-line
        unchecked   /* c
 c */
        {
            g();
        }
        // forgefmt: disable-next-line
        unchecked {/* d
 d */g(  ); } // forgefmt: disable-line
        // forgefmt: disable-next-line
        try c.f(  ) {   g(  ); }/* e
 e */catch { g(  ); } // forgefmt: disable-line
    }
}
";
    assert_formatted(source, expected);
}

#[test]
fn disabled_lines_keep_their_spaces_with_tabs() {
    let source = r"contract C {
    uint256   a;    // forgefmt: disable-line

    // forgefmt: disable-start
    uint256 constant B    = 1;    // first
    uint256 constant CCCC = 2;    /* second */    uint256 d;
    // forgefmt: disable-end

    function f(  )     public     { // forgefmt: disable-line
        g(a,
            b,    c);    // forgefmt: disable-line
    }
}
";
    let expected = r"contract C {
	uint256   a;    // forgefmt: disable-line

	// forgefmt: disable-start
	uint256 constant B    = 1;    // first
	uint256 constant CCCC = 2;    /* second */    uint256 d;
	// forgefmt: disable-end

	function f(  )     public     { // forgefmt: disable-line
		g(a,
			b,    c);    // forgefmt: disable-line
	}
}
";
    let config = || FormatterConfig { style: IndentStyle::Tab, ..Default::default() };
    assert_formatted_with(config(), source, expected);
    assert_formatted_with(config(), expected, expected);
}

#[test]
fn lines_of_trailing_comments_stay_aligned() {
    // The columns are counted in characters.
    let source = r#"contract C {
    string a = unicode"ééééé"; /* first
                                  second */
    uint256 b; /* ü */ /* third
                          fourth */
}
"#;
    assert_formatted(source, source);

    // The printer gives an indented line more space than it has.
    let source = r"contract C {
    struct S {
        uint256 a;
    } /* first
         second */
}
";
    let config = FormatterConfig { line_length: 40, ..Default::default() };
    assert_formatted_with(config, source, source);
}

#[test]
fn comments_stay_beside_items_of_broken_lists() {
    let source = r#"import { A /* a1 */ /* a2 */ , B as C , /* c1 */ /* c2 */ D } from "x.sol" ;
using { f /* f1 */ /* f2 */ as + , L.g , h } for T global ;
"#;
    let expected = r#"import {
    A /* a1 */ /* a2 */,
    B as C, /* c1 */ /* c2 */
    D
} from "x.sol";
using {
    f as + /* f1 */ /* f2 */,
    L.g,
    h
} for T global;
"#;
    let config = || FormatterConfig { line_length: 40, ..Default::default() };
    assert_formatted_with(config(), source, expected);
    assert_formatted_with(config(), expected, expected);
}

#[test]
fn labels_stay_beside_their_list_items() {
    let source = r#"import {
    /* token */ Token,
  /* vault */   Vault, // both
    /* oracle */ Oracle } from "x.sol";
using {
    /* equals */ equals as ==,
    /* add */ add as + } for T global;

contract C {
    uint256[3][3] ltvs = [
        //             0         1         2
        //             USDC      USDT      DAI
        /* 0  USDC */ [LTV_ZERO, LTV_HIGH, LTV_LOW],
        /* 1  USDT */ [LTV_HIGH, LTV_ZERO, LTV_LOW],
        /* 2  DAI  */ [LTV_HIGH, LTV_HIGH, LTV_ZERO]
    ];

    function f() external override(
        /* lending */ ILendingPool,
        /* rewards */ IRewardsController
    ) returns (uint256 amount, uint256 price) {
        (
            /* amount */ amount,
            /* unused */ ,
            /* price */ /* in wei */ price
        ) = oracle.getAmountAndPrice();
        assembly {
            result := staticcall(
                /* gas */ gas(),
                /* to */ target, 0, 0, 0, 0)
        }
        return (
            /* amount */ amount * 2,
            /* price */ price - anotherLongVariableName);
    }
}
"#;
    let expected = r#"import {
    /* token */ Token,
    /* vault */ Vault, // both
    /* oracle */ Oracle
} from "x.sol";
using {
    /* equals */ equals as ==,
    /* add */ add as +
} for T global;

contract C {
    uint256[3][3] ltvs = [
        //             0         1         2
        //             USDC      USDT      DAI
        /* 0  USDC */ [LTV_ZERO, LTV_HIGH, LTV_LOW],
        /* 1  USDT */ [LTV_HIGH, LTV_ZERO, LTV_LOW],
        /* 2  DAI  */ [LTV_HIGH, LTV_HIGH, LTV_ZERO]
    ];

    function f()
        external
        override(
            /* lending */ ILendingPool,
            /* rewards */ IRewardsController
        )
        returns (uint256 amount, uint256 price)
    {
        (
            /* amount */ amount,
            /* unused */,
            /* price */ /* in wei */ price
        ) = oracle.getAmountAndPrice();
        assembly {
            result := staticcall(
                /* gas */ gas(),
                /* to */ target,
                0,
                0,
                0,
                0
            )
        }
        return (
            /* amount */ amount * 2,
            /* price */ price - anotherLongVariableName
        );
    }
}
"#;
    let config = || FormatterConfig { line_length: 62, ..Default::default() };
    assert_formatted_with(config(), source, expected);
    assert_formatted_with(config(), expected, expected);
}

#[test]
fn comments_before_base_contracts_add_no_blank_line() {
    let source = r#"contract C is
    // first
    A,
    /* second */ B {}
contract D is /* first */ AnotherContractWithALongName, /* second */ YetAnotherContract {}
"#;
    let expected = r#"contract C is
    // first
    A,
    /* second */ B
{}

contract D is
    /* first */ AnotherContractWithALongName,
    /* second */ YetAnotherContract
{}
"#;
    let config = || FormatterConfig { line_length: 80, ..Default::default() };
    assert_formatted_with(config(), source, expected);
    assert_formatted_with(config(), expected, expected);
}

#[test]
fn wrapped_inequality_is_idempotent() {
    let source = r#"library L {
    function needPostInteractionCall(MakerTraits makerTraits) internal pure returns (bool) {
        return (MakerTraits.unwrap(makerTraits) & _POST_INTERACTION_CALL_FLAG) != 0;
    }
}
"#;
    let expected = r#"library L {
    function needPostInteractionCall(MakerTraits makerTraits)
        internal
        pure
        returns (bool)
    {
        return (MakerTraits.unwrap(makerTraits) & _POST_INTERACTION_CALL_FLAG)
            != 0;
    }
}
"#;
    let config = || FormatterConfig { line_length: 80, ..Default::default() };
    assert_formatted_with(config(), source, expected);
    assert_formatted_with(config(), expected, expected);
}

#[test]
fn comment_pairs_behind_a_brace_are_indented() {
    let source = r#"contract C {
    function f() external {
        if (a) { /* first */ // second
            b();
        }
        for (;;) { /* first */ // second
            b();
        }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        if (a) {
            /* first */
            // second
            b();
        }
        for (;;) {
            /* first */
            // second
            b();
        }
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);
}

#[test]
fn multiline_comments_do_not_break_the_code_before_them() {
    let source = r#"contract C {
    function f() external {
        a.b().c(d) /* one
            two */ .e();
        a = b.c[d]
        /** doc */ .e(f);
        try a
        /** doc */ .b() { c(); } catch { d(); }
        return new /* one
            two */ A(b);
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        a.b()
            .c(d) /* one
                  two */
            .e();
        a = b.c[d] /**
                    * doc
                    */
            .e(f);
        try a /**
               * doc
               */
            .b() {
            c();
        } catch {
            d();
        }
        return new
            /* one
            two */
            A(b);
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);
}

#[test]
fn comments_that_end_a_list_are_idempotent() {
    let source = r#"contract C {
    function f() external {
        a = type(A /* type */ ).max;
        a = f(b /* value */ ).d;
        (a, b) = (c /** doc */ , d);
        assembly {
            for {} lt(i, n) { i := add(i, 1 /* step */ ) } { mstore(i, 0) }
            function g(a) /* input */ -> b { b := a }
        }
        assembly { function g(a) -> /* output */ b { b := a } }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        a = type(
                A /* type */
            )
            .max;
        a = f(
                b /* value */
            )
            .d;
        (a, b) = (
            c /**
               * doc
               */,
            d
        );
        assembly {
            for {} lt(i, n) {
                i := add(
                    i,
                    1 /* step */
                )
            } { mstore(i, 0) }
            function g(a) /* input */
                ->
                b
            { b := a }
        }
        assembly {
            function g(a) /* output */
                ->
                b
            { b := a }
        }
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);
}

#[test]
fn comments_beside_type_words_stay_in_place() {
    let source = r#"contract C {
    function f(bytes /* unused */ calldata, address[] /* owners */ memory)
        external returns (bytes /* data */ memory)
    {
        uint256[] memory a = new uint256[/* length */ ](3);
        uint256[/* rows */ ][2] memory b;
    }
}
"#;
    let expected = r#"contract C {
    function f(bytes /* unused */ calldata, address[] /* owners */ memory) external returns (bytes /* data */ memory) {
        uint256[] memory a = new uint256 /* length */ [](3);
        uint256 /* rows */ [][2] memory b;
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);
}

#[test]
fn comment_runs_move_before_compound_operators() {
    let source = r#"contract C {
    function f() external {
        a
            /* first */ // second
            += b;
        a -= /* first */ // second
            b;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        a /* first */ // second
            += b;
        a /* first */ // second
            -= b;
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);
}

#[test]
fn one_line_yul_blocks_break_at_the_line_limit() {
    for (flags, stmt) in [
        ("", "mstore(0x40, add(mload(0x40), size))"),
        (r#"("memory-safe") "#, "codeSize := codesize()"),
        (r#"("memory-safe") "#, "if a { if b { f() } }"),
        ("", "if iszero(success) { revert(0, size) }"),
        ("", "{ let size := returndatasize() }"),
        ("", "for {} lt(i, n) { i := add(i, 1) } { f(i) }"),
        ("", "function f(a, b) -> c { c := add(a, b) }"),
        ("", "function f(a) { if a { revert(0, 0) } }"),
    ] {
        let line = format!("        assembly {flags}{{ {stmt} }}");
        let wrap = |assembly: &str| {
            format!("contract C {{\n    function f() external {{\n{assembly}\n    }}\n}}\n")
        };
        let config = |line_length| FormatterConfig { line_length, ..Default::default() };
        let source = wrap(&line);
        assert_formatted_with(config(line.len()), &source, &source);

        let expected = wrap(&format!("        assembly {flags}{{\n            {stmt}\n        }}"));
        assert_formatted_with(config(line.len() - 1), &source, &expected);
        assert_formatted_with(config(line.len() - 1), &expected, &expected);
    }
}

#[test]
fn code_is_measured_without_comments_that_end_a_list() {
    let source = r#"contract C {
    function f() external {
        if (errorSelector == bytes4(0x4e487b71) /* Panic(uint256) */ ) {
            a();
        }
        require(errorSelector == bytes4(0x4e487b71) /* Panic(uint256) */ );
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        if (
            errorSelector == bytes4(0x4e487b71) /* Panic(uint256) */
        ) {
            a();
        }
        require(
            errorSelector == bytes4(0x4e487b71) /* Panic(uint256) */
        );
    }
}
"#;
    let config = || FormatterConfig { line_length: 60, ..Default::default() };
    assert_formatted_with(config(), source, expected);
    assert_formatted_with(config(), expected, expected);
}

#[test]
fn function_type_on_several_lines_is_measured_on_one() {
    let source = r#"contract C {
    function f() external {
        function(MemoryPointer, uint256)
            internal
            pure
            returns (MemoryPointer) next = MemoryPointerLib.pptrOffset;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        function(MemoryPointer, uint256) internal pure returns (MemoryPointer) next =
            MemoryPointerLib.pptrOffset;
    }
}
"#;
    let config = || FormatterConfig { line_length: 85, ..Default::default() };
    assert_formatted_with(config(), source, expected);
    assert_formatted_with(config(), expected, expected);
}

#[test]
fn one_line_yul_blocks_respect_narrow_limits() {
    let inline = r#"contract C {
    function f() external {
        assembly {
            if eq(x, 1) { mstore(0, add(x, 1)) }
        }
    }
}
"#;
    let broken = r#"contract C {
    function f() external {
        assembly {
            if eq(x, 1) {
                mstore(0, add(x, 1))
            }
        }
    }
}
"#;
    // The printer keeps a minimum of space behind the indentation, which blocks do not need.
    for (line_length, expected) in [(47, broken), (48, inline)] {
        let config = || FormatterConfig { line_length, ..Default::default() };
        assert_formatted_with(config(), &inline.replace(", ", ","), expected);
        assert_formatted_with(config(), expected, expected);
    }
}

#[test]
fn yul_blocks_are_measured_with_their_comments() {
    let source = r#"contract C {
    function f() external {
        assembly { function g(a, b) -> c { f( /* c */ a, b) } }
    }
}
"#;
    for (line_length, expected) in [
        (63, source),
        (
            62,
            r#"contract C {
    function f() external {
        assembly {
            function g(a, b) -> c { f( /* c */ a, b) }
        }
    }
}
"#,
        ),
        (
            53,
            r#"contract C {
    function f() external {
        assembly {
            function g(a, b) -> c {
                f( /* c */ a, b)
            }
        }
    }
}
"#,
        ),
    ] {
        let config = FormatterConfig { line_length, ..Default::default() };
        assert_formatted_with(config.clone(), source, expected);
        assert_formatted_with(config, expected, expected);
    }
}

#[test]
fn values_below_a_comment_are_indented() {
    let source = r#"contract C {
    Foo internal someVariable = /* c */ firstObject.secondMember.thirdMember.fourthMember;
    mapping(address => uint256) internal balances = /* c */ firstObject.secondMember.third;

    function f() external {
        someValue.innerValue = /* c */ firstObject.secondMember.thirdMember.fourthMember;
        Foo memory someVariable = /* c */ (firstItem, secondItem, thirdItem, fourthItem, fifth);
        mapping(address => uint256) storage balances = /* c */ firstCondition ? second : third;
        function(uint256) external returns (bool) callback = /* c */ firstObject.secondMember;
        someValue.innerValue = /* c */ firstObject.someFunction(firstArgument, secondArgument);
        uint256 someVariable = /* c */ firstOperand + secondOperand * thirdOperand - fourth;
        someValue.innerValue = /* c */ "some string that does not fit beside the comment";
        someValue.innerValue = /* c */ -firstObject.secondMember.thirdMember.fourthMember;
        someValue = /* c */ shortValue;
    }
}
"#;
    let expected = r#"contract C {
    Foo internal someVariable = /* c */
        firstObject.secondMember.thirdMember.fourthMember;
    mapping(address => uint256) internal balances = /* c */
        firstObject.secondMember.third;

    function f() external {
        someValue.innerValue = /* c */
            firstObject.secondMember.thirdMember.fourthMember;
        Foo memory someVariable = /* c */
            (firstItem, secondItem, thirdItem, fourthItem, fifth);
        mapping(address => uint256) storage balances = /* c */
            firstCondition ? second : third;
        function(uint256) external returns (bool) callback = /* c */
            firstObject.secondMember;
        someValue.innerValue = /* c */
            firstObject.someFunction(firstArgument, secondArgument);
        uint256 someVariable = /* c */
            firstOperand + secondOperand * thirdOperand - fourth;
        someValue.innerValue = /* c */
            "some string that does not fit beside the comment";
        someValue.innerValue = /* c */
            -firstObject.secondMember.thirdMember.fourthMember;
        someValue = /* c */ shortValue;
    }
}
"#;
    let config = FormatterConfig { line_length: 75, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn chains_that_break_at_a_comment_are_indented() {
    let source = r#"contract C {
    function f() external {
        firstObject. /* c */ someFunction({firstArgument: firstValue});
        firstObject /* c */ .someFunction(firstArgument, secondArgument);
        someValue = firstObject. /* c */ someFunction(firstArgument, second);
        firstObject.someFunction({firstArgument: firstValue}). /* c */ secondMember;
        firstObject /* c */ .someMember;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        firstObject /* c */
            .someFunction({firstArgument: firstValue});
        firstObject /* c */
            .someFunction(firstArgument, secondArgument);
        someValue = firstObject /* c */
            .someFunction(firstArgument, second);
        firstObject.someFunction({
            firstArgument: firstValue
        }) /* c */
            .secondMember;
        firstObject /* c */.someMember;
    }
}
"#;
    let config = FormatterConfig { line_length: 60, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn yul_blocks_fit_behind_their_header() {
    for (line_length, source, expected) in [
        (
            68,
            r#"contract C {
    function f() external {
        assembly {
            function someFunction(firstArgument, second) -> result { result := add(1, second) }
        }
    }
}
"#,
            r#"contract C {
    function f() external {
        assembly {
            function someFunction(firstArgument, second) -> result {
                result := add(1, second)
            }
        }
    }
}
"#,
        ),
        (
            70,
            r#"contract C {
    function f() external {
        assembly {
            function /* c */
            someFunction(firstArgument, second) -> result { result := add(1, second) }
        }
    }
}
"#,
            r#"contract C {
    function f() external {
        assembly {
            function /* c */
            someFunction(firstArgument, second) -> result {
                result := add(1, second)
            }
        }
    }
}
"#,
        ),
    ] {
        let config = FormatterConfig { line_length, ..Default::default() };
        assert_formatted_with(config.clone(), source, expected);
        assert_formatted_with(config, expected, expected);
    }
}

#[test]
fn only_colons_of_ternaries_are_padded() {
    for (line_length, source, expected) in [
        (
            47,
            r#"contract C {
    function f() external {
        someValue = firstArray[firstIndex
            :secondIndex];
    }
}
"#,
            r#"contract C {
    function f() external {
        someValue =
            firstArray[firstIndex:secondIndex];
    }
}
"#,
        ),
        (
            49,
            r#"contract C {
    function f() external {
        (bool success, bytes memory result) = someTarget.call{value
            : someValue}("");
    }
}
"#,
            r#"contract C {
    function f() external {
        (bool success, bytes memory result) =
            someTarget.call{value: someValue}("");
    }
}
"#,
        ),
        (
            68,
            r#"contract C {
    function f() external {
        Foo memory someValue = Foo({firstField
            : firstValue, secondField: secondValue});
    }
}
"#,
            r#"contract C {
    function f() external {
        Foo memory someValue =
            Foo({firstField: firstValue, secondField: secondValue});
    }
}
"#,
        ),
    ] {
        let config = FormatterConfig { line_length, ..Default::default() };
        assert_formatted_with(config.clone(), source, expected);
        assert_formatted_with(config, expected, expected);
    }
}

#[test]
fn code_is_measured_without_the_comments_behind_it() {
    let source = r#"contract C {
    function f() external {
        if (firstCondition || secondCondition) /* c */ { someFunction(); }
        firstObject.someMethod{value: someValue}( /* c */ someArgument);
        (accountBalance, beneficiaryList) = (collateralFactor, /* c */ debtTokenAmount);
        assembly { let firstValue := secondVal } /* c */ /* d */
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        if (
            firstCondition || secondCondition /* c */
        ) {
            someFunction();
        }
        firstObject.someMethod{value: someValue}( /* c */
            someArgument
        );
        (accountBalance, beneficiaryList) = (
            collateralFactor, /* c */
            debtTokenAmount
        );
        assembly { let firstValue := secondVal } /* c */ /* d */
    }
}
"#;
    let config = FormatterConfig { line_length: 50, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn comments_in_paths_stay_before_the_dot() {
    let source = r#"contract C is A. /* c */ B {
    using A. /* c */ B for D;
    A. /* c */ B internal b;

    function f() external A /* c */ .m {
        emit A. // c
            E();
        revert SomeContract. /* c */ SomeError({first: someValue, second: otherValue});
        assembly { a. /* c */ slot := b /* d */ .offset }
    }
}
"#;
    let expected = r#"contract C is A /* c */.B {
    using A /* c */.B for D;
    A /* c */.B internal b;

    function f() external A /* c */.m {
        emit A // c
            .E();
        revert SomeContract /* c */.SomeError({
            first: someValue, second: otherValue
        });
        assembly { a /* c */.slot := b /* d */.offset }
    }
}
"#;
    let config = FormatterConfig { line_length: 60, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn comments_before_returns_are_separated() {
    let source = r#"contract C {
    function f() external {
        try a.b() /* c */ returns (uint256 d) {} catch {}
        try a.b() returns ( /* c */ uint256 d) {} catch {}
        try someContract.someFunction(firstArgument, second) /* c */ returns (uint256 d) {} catch {}
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        try a.b() /* c */ returns (uint256 d) {} catch {}
        try a.b() returns ( /* c */ uint256 d) {} catch {}
        try someContract.someFunction(
            firstArgument, second
        ) /* c */ returns (
            uint256 d
        ) {}
            catch {}
    }
}
"#;
    let config = FormatterConfig { line_length: 70, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn operands_stay_beside_the_comments_before_them() {
    let source = r#"contract C {
    function f() external {
        a = - /* c */ b;
        a = ~ /* c */ /* d */ b;
        ++ /* c */ b;
        someValue = !someCondition && ~ /* c */ otherCondition;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        a = -/* c */ b;
        a = ~/* c */ /* d */ b;
        ++/* c */ b;
        someValue = !someCondition
            && ~/* c */ otherCondition;
    }
}
"#;
    let config = FormatterConfig { line_length: 55, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn wrapped_comments_settle_in_one_run() {
    let source = r#"contract C {
    event /* c */ FirstTransfer(address indexed sender, uint256 amount);

    function f() external {
        (firstBalance, secondBalance) /* c */ = (firstAmount, secondAmount);
        firstBalance[secondBalance] = /* some longer words here */ secondAmount;
        if (a) { f(); } /* if (firstBalance != 0) */ else { g(); }
        for (i = 0; i < someLimit; i++) /* each of the items */ { f(); }
        uint256[] memory someValues = new uint256 /* c */ [](3);
    }
}
"#;
    let expected = r#"contract C {
    event /* c */ FirstTransfer(
        address indexed sender, uint256 amount
    );

    function f() external {
        (firstBalance, secondBalance) = /* c */
            (firstAmount, secondAmount);
        firstBalance[secondBalance] = /* some longer words
                here */
            secondAmount;
        if (a) {
            f();
        } /* if (firstBalance != 0) */ else {
            g();
        }
        for (i = 0; i < someLimit; i++)
        /* each of the items */ {
            f();
        }
        uint256[] memory someValues = new uint256
        /* c */ [](3);
    }
}
"#;
    let config = FormatterConfig { line_length: 60, wrap_comments: true, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn wrapped_multi_line_comments_settle_in_one_run() {
    let source = r#"contract C {
    function f() external {
        firstValue = /* some words
        and more */ secondValue;
        for (i = 0; i < 9; i++) /* some words
        and more */ { f(); }
        g(firstValue /* some words
        and more */, secondValue);
        try /* some words
        and more */ a.b() {} catch {}
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        firstValue = /* some words
                and more */
            secondValue;
        for (i = 0; i < 9; i++)
        /* some words
        and more */
        {
            f();
        }
        g(
            firstValue /* some words
                and more */,
            secondValue
        );
        try /* some words
            and more */ a.b() {}
            catch {}
    }
}
"#;
    let config = FormatterConfig { wrap_comments: true, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config.clone(), expected, expected);

    let expected = expected.replace("    ", "\t");
    let config = FormatterConfig { style: IndentStyle::Tab, ..config };
    assert_formatted_with(config.clone(), source, &expected);
    assert_formatted_with(config, &expected, &expected);
}

#[test]
fn comments_in_address_payable_count_like_those_behind_types() {
    let source = r#"contract C {
    function f() external {
        address /* note */ payable account = payable(receiver);
        uint256 /* some note */ amount = balanceOf(receiver);
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        address payable /* note */ account = payable(receiver);
        uint256 /* some note */ amount = balanceOf(receiver);
    }
}
"#;
    // The declarations only fit without their comments.
    let config = FormatterConfig { line_length: 60, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn values_stay_beside_the_last_line_of_a_comment() {
    let source = r#"contract C {
    function f() external {
        accountBalance = firstValue = /* some words
        and more */ secondValue;
        someValue /* some words
        and more */ = anotherValue;
        function(uint256) external returns (bool) g /* some words
        and more */ = h;
        function(uint256) external returns (bool) g /* note */ = h;
        someValue = /* some words
        and more */ anotherValueThatDoesNotFit;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        accountBalance = firstValue = /* some words
                                      and more */ secondValue;
        someValue = /* some words
                    and more */ anotherValue;
        function(uint256)
            external returns (bool) g = /* some words
                                        and more */
            h;
        function(uint256)
            external returns (bool) g = /* note */
            h;
        someValue = /* some words
                    and more */
            anotherValueThatDoesNotFit;
    }
}
"#;
    let config = FormatterConfig { line_length: 48, ..Default::default() };
    assert_formatted_with(config.clone(), source, expected);
    assert_formatted_with(config, expected, expected);
}

#[test]
fn yul_blocks_behind_copied_lines_use_the_space_of_the_last_one() {
    let source = r#"contract C {
    function f() external {
        // forgefmt: disable-next-line
        assembly { for // some words
        { let i := 0 } lt(i, n) { i := add(i, 1) } { mstore(add(output, mul(i, 0x20)), keccak256(add(input, i), 0x20)) } }
        // forgefmt: disable-next-line
        assembly { for // some words
        { let i := 0 } lt(i, n) { i := add(i, 1) } { mstore(add(outputs, mul(i, 0x20)), keccak256(add(input, i), 0x20)) } }
        // forgefmt: disable-next-line
        assembly   /* some
        words */   { function g(a, b) -> c { c := add(a, b) } }
        assembly { function g(a,   /* some words */ // forgefmt: disable-line
        b) -> c { c := add(a, b) } }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        // forgefmt: disable-next-line
        assembly { for // some words
        { let i := 0 } lt(i, n) { i := add(i, 1) } { mstore(add(output, mul(i, 0x20)), keccak256(add(input, i), 0x20)) }
        }
        // forgefmt: disable-next-line
        assembly { for // some words
        { let i := 0 } lt(i, n) { i := add(i, 1) } {
                mstore(add(outputs, mul(i, 0x20)), keccak256(add(input, i), 0x20))
            }
        }
        // forgefmt: disable-next-line
        assembly   /* some
        words */
        { function g(a, b) -> c { c := add(a, b) } }
        assembly { function g(a,   /* some words */ // forgefmt: disable-line
        b) -> c { c := add(a, b) }
        }
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);
}

#[test]
fn bracket_spacing_keeps_broken_values_stable() {
    let source = r#"contract C {
    function f() external {
        return router.send{ value: address(this).balance }(destinationChainSelector, validatedMessage, feeToken, someMoreData);
        return (vars.relayedCallSuccess ? RelayCallStatus.OK : RelayCallStatus.RelayedCallFailed, vars.relayedReturnValue);
        return manager == account || IRegistry(accessControlRegistry).hasRole(
            indefiniteWhitelisterRole, account, someOtherArgument
        );
        uint256 num = IEthBridge(address(bridge)).enqueueDelayedMessage(
            INITIALIZATION_MSG_TYPE, address(0), keccak256(initMsg)
        );
        proxyAddress = address(
            new DapiProxy{ salt: keccak256(metadata) }(
                api3ServerV1, keccak256(abi.encodePacked(dapiName))
            )
        );
        (bool _success, bytes memory _result) = address(this).staticcall(
            abi.encodeWithSelector(LegacyPriceFeedSolver.solve.selector, feedId, someMoreData)
        );
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        return router.send{ value: address(this).balance }(
            destinationChainSelector, validatedMessage, feeToken, someMoreData
        );
        return
            (vars.relayedCallSuccess ? RelayCallStatus.OK : RelayCallStatus.RelayedCallFailed, vars.relayedReturnValue);
        return manager == account
            || IRegistry(accessControlRegistry).hasRole(indefiniteWhitelisterRole, account, someOtherArgument);
        uint256 num =
            IEthBridge(address(bridge)).enqueueDelayedMessage(INITIALIZATION_MSG_TYPE, address(0), keccak256(initMsg));
        proxyAddress =
            address(new DapiProxy{ salt: keccak256(metadata) }(api3ServerV1, keccak256(abi.encodePacked(dapiName))));
        (bool _success, bytes memory _result) =
            address(this).staticcall(abi.encodeWithSelector(LegacyPriceFeedSolver.solve.selector, feedId, someMoreData));
    }
}
"#;
    let config = Arc::new(FormatterConfig { bracket_spacing: true, ..Default::default() });
    assert_data_eq!(format(source, Path::new("test.sol"), config), expected);

    // The first run decides like the next one, also where a value fits exactly.
    for line_length in 40..=130 {
        let config = FormatterConfig { line_length, bracket_spacing: true, ..Default::default() };
        let formatted = format(source, Path::new("test.sol"), Arc::new(config));
        assert_eof(&formatted);
    }
}

#[test]
fn commented_values_stay_beside_return() {
    let source = r#"contract C {
    function f() external {
        return super.outboundTransferCustomRefund(
            _l1Token,
            _refundTo // c
            ,
            _to,
            _amount,
            _maxGas,
            _gasPriceBid,
            _data
        );
        return
            (
                hex"0f", // 01111
                _EIP712Name(), _EIP712Version(), block.chainid, address(this), bytes32(0), new uint256[](0)
            );
        return someFunction(otherFunction(firstArgument, /* c */ secondArgument), thirdArgument, fourthArgument);
        return SomeStruct({firstField: firstValue, /* c */
            secondField: secondValue, thirdField: thirdValue});
        return someFunction{value: someValue /* c */, gas: someGas}(firstArgument, secondArgument, thirdArgument);
        return someObject.someFunctionWithALongName(firstArgument, secondArgument, thirdArgument, fourthArgument, another);
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        return super.outboundTransferCustomRefund(
            _l1Token,
            _refundTo, // c
            _to,
            _amount,
            _maxGas,
            _gasPriceBid,
            _data
        );
        return (
            hex"0f", // 01111
            _EIP712Name(),
            _EIP712Version(),
            block.chainid,
            address(this),
            bytes32(0),
            new uint256[](0)
        );
        return someFunction(
            otherFunction(
                firstArgument,
                /* c */
                secondArgument
            ),
            thirdArgument,
            fourthArgument
        );
        return SomeStruct({
            firstField: firstValue, /* c */
            secondField: secondValue,
            thirdField: thirdValue
        });
        return someFunction{
            value: someValue /* c */,
            gas: someGas
        }(
            firstArgument, secondArgument, thirdArgument
        );
        return
            someObject.someFunctionWithALongName(firstArgument, secondArgument, thirdArgument, fourthArgument, another);
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for bracket_spacing in [false, true] {
            let config = FormatterConfig { line_length, bracket_spacing, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

#[test]
fn comments_are_measured_as_printed() {
    let source = r#"contract C {
    function f() external {
        (firstValue /* c */ , secondValue) = someFunction(firstArgument, second);
        (firstValue,
        /* c */ secondValue) = someFunction(firstArgument, second);
        uint256
        /* c */ /* d */ [] memory values = new uint256[](3);
        return someObject.someFunction(
            firstArgument // c
            , secondArgument, thirdArgument);
        return someObject.someFunction(firstArgument,  // c
            secondArgument, thirdArgument);
        return someFunction(otherFunction(firstArgument /* c */
            , secondArgument), thirdArgument, fourthArgument);
        return SomeStruct({ /* c */
            firstField: firstValue, /* d */ secondField: secondValue });
        return someFunction{ /* c */ value: someValue, gas: someGas /* d */ }(firstArgument, second);
        return someFunction(firstArgument, /* c ( */
            secondArgument, thirdArgument);
        return someFunction(firstArgument // c (
            , secondArgument, thirdArgument);
        return someFunction(/* c */ firstArgument, /* d */ secondArgument /* e */
            , thirdArgument);
        return someFunction("/*", firstArgument // c
            , secondArgument, thirdArgument);
    }
}
"#;
    for line_length in 40..=110 {
        for bracket_spacing in [false, true] {
            let config = FormatterConfig { line_length, bracket_spacing, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

// <https://github.com/foundry-rs/foundry/issues/4164>
// <https://github.com/foundry-rs/foundry/issues/4451>
#[test]
fn comments_before_a_comma_stay_with_their_item() {
    let source = r#"import {A /* a */, B as C /* c */, D} from "x.sol";

contract E is A /* a */, B {
    using {f /* f */, g} for uint256;

    event F(address /* a */, address b);
    error G(address /* a */, address b);
    enum H { A /* a */, B /* b */, C }

    function transferFrom(address /* from */, address /* to */, uint256 /* value */ ) public {
        revert("locked");
    }

    function approve(address /*owner*/, uint256 /*amount*/ ) public override(A /* a */, B) m(a /* a */, b) {}

    function f() external returns (uint256 /* a */, uint256 /* b */) {
        g(a /* a */, b);
        g({a: 1 /* a */, b: 2});
        g{value: 1 /* a */, gas: 2}();
        emit F(a /* a */ /* b, */, b);
        (uint256 a /* a */, uint256 b) = h();
        (a /* a */, , b) = h();
        uint256[2] memory c = [a /* a */, b];
        g(a // a
            , b);
        g(a /* a */ // b
            , /* c */ c);
        return (a /* a */, b);
    }

    function h() external {
        assembly {
            function i(a /* a */, b) -> c /* c */, d {}
            let x /* x */, y := i(a /* a */, b)
            x /* x */, y := i(a, b)
        }
    }
}
"#;
    let expected = r#"import {A /* a */, B as C /* c */, D} from "x.sol";

contract E is A /* a */, B {
    using {f /* f */, g} for uint256;

    event F(
        address /* a */,
        address b
    );
    error G(address /* a */, address b);
    enum H {
        A /* a */,
        B /* b */,
        C
    }

    function transferFrom(
        address /* from */,
        address /* to */,
        uint256 /* value */
    )
        public
    {
        revert("locked");
    }

    function approve(
        address /*owner*/,
        uint256 /*amount*/
    )
        public
        override(A /* a */, B)
        m(
            a /* a */,
            b
        )
    {}

    function f()
        external
        returns (
            uint256 /* a */,
            uint256 /* b */
        )
    {
        g(
            a /* a */,
            b
        );
        g({
            a: 1 /* a */,
            b: 2
        });
        g{
            value: 1 /* a */,
            gas: 2
        }();
        emit F(
            a /* a */ /* b, */,
            b
        );
        (uint256 a /* a */, uint256 b) = h();
        (a /* a */,, b) = h();
        uint256[2] memory c = [a /* a */, b];
        g(
            a, // a
            b
        );
        g(
            a /* a */, // b
            /* c */
            c
        );
        return (a /* a */, b);
    }

    function h() external {
        assembly {
            function i(a /* a */, b) ->
                c /* c */,
                d
            {}
            let x /* x */, y := i(a /* a */, b)
            x /* x */, y := i(a, b)
        }
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for wrap_comments in [false, true] {
            let config = FormatterConfig { line_length, wrap_comments, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

#[test]
fn comments_behind_catch_parameters_stay_in_the_list() {
    let source = r#"contract C {
    function f() external {
        try this.f() {} catch Error(string memory /* r */) {}
        try this.f() {} catch Error(string memory /* r */) { a(); }
        try this.f() {} catch (bytes memory /* r */) { a(); }
        try this.f() {} catch Error(/* l */ string memory) { a(); }
        try this.f() {} catch Error(string memory /* r */ /* s */) { a(); b(); }
        try this.f() {} catch Error(string /* q */ memory /* r */) { a(); b(); }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        try this.f() {} catch Error(string memory /* r */) {}
        try this.f() {}
        catch Error(string memory /* r */) {
            a();
        }
        try this.f() {}
        catch (bytes memory /* r */) {
            a();
        }
        try this.f() {}
        catch Error(
            /* l */
            string memory
        ) {
            a();
        }
        try this.f() {}
        catch Error(string memory /* r */ /* s */) {
            a();
            b();
        }
        try this.f() {}
        catch Error(
            string /* q */ memory /* r */
        ) {
            a();
            b();
        }
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);
}

#[test]
fn comments_before_the_first_return_value_stay_in_the_list() {
    let source = r#"contract C {
    function f() external {
        try a.b() returns (
            // slither-disable-next-line uninitialized-local
            uint256 c,
            // The second value.
            uint256 d
        ) {
            e();
        } catch {}
        try a.b() returns ( // Behind the parenthesis.
            // Before the value.
            uint256 c
        ) {
            e();
        } catch {}
        try a.b() returns (
            /* First. */
            /* Second. */ uint256 c
        ) {
            e();
        } catch {}
        try a.b() /* a */ returns /* b */ (/* c */ uint256 c, /* d */ uint256 d) {
            e();
        } catch {}
        try a.b()
            // Before the list.
            returns (uint256 c)
        {
            e();
        } catch {}
        try a.b() returns (
            // Before a disabled line.
            uint256   c, // forgefmt: disable-line
            uint256   d
        ) {
            e();
        } catch {}
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        try a.b() returns (
            // slither-disable-next-line uninitialized-local
            uint256 c,
            // The second value.
            uint256 d
        ) {
            e();
        } catch {}
        try a.b() returns ( // Behind the parenthesis.
            // Before the value.
            uint256 c
        ) {
            e();
        } catch {}
        try a.b() returns (
            /* First. */
            /* Second. */ uint256 c
        ) {
            e();
        } catch {}
        try a.b() /* a */ /* b */ returns ( /* c */ uint256 c, /* d */ uint256 d) {
            e();
        } catch {}
        try a.b()
        // Before the list.
        returns (
            uint256 c
        ) {
            e();
        } catch {}
        try a.b() returns (
            // Before a disabled line.
            uint256   c, // forgefmt: disable-line
            uint256   d
        ) {
            e();
        } catch {}
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for wrap_comments in [false, true] {
            let config = FormatterConfig { line_length, wrap_comments, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

#[test]
fn comments_at_the_end_of_for_heads_stay_inside() {
    let source = r#"contract C {
    function f() external {
        for (uint256 i = 0; i < n; /* Incremented in the body. */) {
            a();
        }
        for (uint256 i = 0; i < n; /* Incremented in the body. */
        ) {
            a();
        }
        for (uint256 i = 0; i < n;
            // Incremented in the body.
        ) {
            a();
        }
        for (uint256 i = 0; i < n; ++i /* Unchecked. */) {
            a();
        }
        for (uint256 i = 0; i < n; ++i // Unchecked.
        ) {
            a();
        }
        for (;; /* Forever. */) a();
        for (uint256 i = 0; i < n; /* a */ /* b */) /* c */ /* d */ {
            a();
        }
        for (uint256 i = 0; i < n; ++i) /* Behind the head. */ {
            a();
        }
        for (uint256 i = 0; i < n; ++i)
        // forgefmt: disable-next-line
        /* Behind the head. */{ a(); }
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        for (uint256 i = 0; i < n; /* Incremented in the body. */) {
            a();
        }
        for (
            uint256 i = 0;
            i < n; /* Incremented in the body. */
        ) {
            a();
        }
        for (
            uint256 i = 0;
            i < n;
            // Incremented in the body.
        ) {
            a();
        }
        for (uint256 i = 0; i < n; ++i /* Unchecked. */) {
            a();
        }
        for (
            uint256 i = 0;
            i < n;
            ++i // Unchecked.
        ) {
            a();
        }
        for (;; /* Forever. */) {
            a();
        }
        for (uint256 i = 0; i < n; /* a */ /* b */) /* c */ /* d */ {
            a();
        }
        for (uint256 i = 0; i < n; ++i) /* Behind the head. */ {
            a();
        }
        for (uint256 i = 0; i < n; ++i)
        // forgefmt: disable-next-line
        /* Behind the head. */{ a(); }
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for wrap_comments in [false, true] {
            let config = FormatterConfig { line_length, wrap_comments, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

#[test]
fn comments_before_bodies_without_braces_go_into_their_blocks() {
    let source = r#"contract C {
    function f() external {
        if (a)
            // Why this is called.
            b();
        if (a) // Why this is checked.
            // Why this is called.
            b();
        if (a) /* Beside the condition. */ b();
        if (
            a
            // Inside the condition.
        )
            /* Before the call. */ b();
        if (a)
            // First.
            b();
        else if (c)

            // Second.

            d();
        else
            // Third.
            e();
        if (a) b();
        else
            // The only branch with a comment.
            e();
        if (a)
            for (uint256 i = 0; i < n; ++i)
                // Nested.
                b();
        while (a)
            /* First.
             * Second. */
            b();
        for (uint256 i = 0; i < n; ++i) // Behind the head.
            // Before the call.
            b();
        do
            // Before the call.
            b();
        while (a);
        if (a)
            // Before a disabled line.
            b(
                1,  2, // forgefmt: disable-line
                3
            );
        if (a)
            // forgefmt: disable-next-line
            b( 1 );
        if (a)
            // The braces would go into the disabled line.
            b( 1 ); // forgefmt: disable-line
        if ( a ) // forgefmt: disable-line
            // The brace would go into the disabled line.
            b( 1 );
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        if (a) {
            // Why this is called.
            b();
        }
        if (
            a // Why this is checked.
        ) {
            // Why this is called.
            b();
        }
        if (
            a /* Beside the condition. */
        ) {
            b();
        }
        if (
            a
            // Inside the condition.
        ) {
            /* Before the call. */
            b();
        }
        if (a) {
            // First.
            b();
        } else if (c) {
            // Second.
            d();
        } else {
            // Third.
            e();
        }
        if (a) {
            b();
        } else {
            // The only branch with a comment.
            e();
        }
        if (a) {
            for (uint256 i = 0; i < n; ++i) {
                // Nested.
                b();
            }
        }
        while (a) {
            /* First.
             * Second. */
            b();
        }
        for (uint256 i = 0; i < n; ++i) // Behind the head.
        {
            // Before the call.
            b();
        }
        do {
            // Before the call.
            b();
        } while (a);
        if (a) {
            // Before a disabled line.
            b(
                1,  2, // forgefmt: disable-line
                3
            );
        }
        if (a)
        // forgefmt: disable-next-line
            b( 1 );
        if (a)
        // The braces would go into the disabled line.
        b( 1 ); // forgefmt: disable-line
        if ( a ) // forgefmt: disable-line
        // The brace would go into the disabled line.
        {
            b(1);
        }
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for single_line_statement_blocks in
        [SingleLineBlockStyle::Single, SingleLineBlockStyle::Multi, SingleLineBlockStyle::Preserve]
    {
        for line_length in 40..=120 {
            let config =
                FormatterConfig { line_length, single_line_statement_blocks, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

#[test]
fn comments_behind_types_stay_before_the_attributes() {
    let source = r#"contract C {
    mapping(address => Oracle) /* signer OR transmitter address */ internal s_oracles;
    uint256[] /* a */ public /* b */ values;
    uint256 /* a */ /* b */ public constant /* c */ ONE = 1;
    uint256 /* a */ constant public TWO = 2;
    uint256 constant /* a */ public THREE = 3;
    uint256 /* a */ public override /* b */ four;
    function(uint256) external /* a */ internal callback;
    mapping(address => uint256) // Behind the type.
        public balances;
    mapping(address => uint256)
        // Before the attribute.
        public allowances;
    uint256 /* a */ five;

    function f(string /* a */ memory a, bytes calldata /* b */ b, uint256 /* c */ c) external {
        string /* a */ memory x = a;
        string // Behind the type.
            memory y = a;
    }
}
"#;
    let expected = r#"contract C {
    mapping(address => Oracle) /* signer OR transmitter address */ internal s_oracles;
    uint256[] /* a */ public /* b */ values;
    uint256 /* a */ /* b */ public constant /* c */ ONE = 1;
    uint256 /* a */ public constant TWO = 2;
    uint256 public constant /* a */ THREE = 3;
    uint256 /* a */ public override /* b */ four;
    function(uint256) external /* a */ internal callback;
    mapping(address => uint256) // Behind the type.
        public balances;
    mapping(address => uint256)
        // Before the attribute.
        public allowances;
    uint256 /* a */ five;

    function f(string /* a */ memory a, bytes calldata /* b */ b, uint256 /* c */ c) external {
        string /* a */ memory x = a;
        string // Behind the type.
            memory y = a;
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for wrap_comments in [false, true] {
            let config = FormatterConfig { line_length, wrap_comments, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

#[test]
fn call_args_behind_disabled_callees_keep_their_indentation() {
    // The line before each call is disabled as well, or the callee is a chain.
    let source = r#"contract C {
    function f() external {
        a(); // forgefmt: disable-line
        b.c( // forgefmt: disable-line
            dddddddddddddddddddd,
            e
        );
        // forgefmt: disable-next-line
        a();
        b( // forgefmt: disable-line
            dddddddddddddddddddd,
            e
        );
        a(); // forgefmt: disable-line
        emit E( // forgefmt: disable-line
            dddddddddddddddddddd,
            e
        );
        b.c.d( // forgefmt: disable-line
            dddddddddddddddddddd,
            e
        );
        uint256 x = b(x).c( // forgefmt: disable-line
            dddddddddddddddddddd,
            e
        );
        require(
            b(x).c( // forgefmt: disable-line
                dddddddddddddddddddd,
                e
            ),
            "f"
        );
        // The links behind the arguments still get an indentation of their own.
        b(x).c( // forgefmt: disable-line
                dddddddddddddddddddd,
                e
            )
            .d();
    }
}
"#;
    assert_formatted(source, source);

    for line_length in 40..=120 {
        let config = FormatterConfig { line_length, ..Default::default() };
        assert_eq!(format(source, Path::new("test.sol"), Arc::new(config)), source);
    }
}

#[test]
fn directives_are_not_wrapped() {
    let source = r#"contract C {
    function f() external {
        a(); // forge-lint: disable-line(erc20-unchecked-transfer)
        a(); // slither-disable-next-line arbitrary-send-erc20,reentrancy-eth
        a(); // solhint-disable-line avoid-low-level-calls, reason-string
        a(); // aderyn-ignore-next-line(reentrancy-state-change, unused-import)
        b(); // forgefmt: disable-next-item
        c(  );
        // forge-lint: disable-next-line(erc20-unchecked-transfer, unsafe-typecast)
        a();
        /* slither-disable-next-line arbitrary-send-erc20,reentrancy-eth */
        a();
        /// forge-lint: disable-next-line(erc20-unchecked-transfer, unsafe-typecast)
        a();
        a(); // Other comments are still wrapped.
    }
}
"#;
    let expected = source.replace("still wrapped.", "still\n        // wrapped.");

    for line_length in 40..=120 {
        let config = FormatterConfig { line_length, wrap_comments: true, ..Default::default() };
        let formatted = format(source, Path::new("test.sol"), Arc::new(config));
        assert_eq!(formatted, if line_length < 49 { expected.as_str() } else { source });
    }
}

#[test]
fn comments_moved_into_blocks_do_not_swallow_disabled_code() {
    let source = r#"contract C {
    function f() external {
        try a.b()
        /* a */ /* b */ // forgefmt: disable-next-item
        { c( 1 ); } catch
        /* a */ /* b */ // forgefmt: disable-next-item
        { d( 1 ); }
        try a.b()
        /* a */ /* b */ /* c */ // forgefmt: disable-next-item
        {
            c( 1 );
        } catch {}
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        try a.b() {
            /* a */ /* b */ // forgefmt: disable-next-item
            c( 1 );
        } catch {
            /* a */ /* b */ // forgefmt: disable-next-item
            d( 1 );
        }
        try a.b() {
            /* a */ /* b */ /* c */ // forgefmt: disable-next-item
            c( 1 );
        } catch {}
    }
}
"#;
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for wrap_comments in [false, true] {
            let config = FormatterConfig { line_length, wrap_comments, ..Default::default() };
            assert_eq!(format(source, Path::new("test.sol"), Arc::new(config)), expected);
        }
    }
}

#[test]
fn disable_line_directives_behind_comments_stay_on_their_line() {
    let source = r"contract C {
    function f() external {
        a();
        /* a */ /* b */ // forgefmt: disable-line
        b( 1 );
        if (a)
        /* a */ // forgefmt: disable-line
        { b( 1 ); }
        while (a)
        /* a */ // forgefmt: disable-line
        { b( 1 ); }
        do
        /* a */ // forgefmt: disable-line
        { b( 1 ); } while (a);
        for (uint256 i = 0; i < n; ++i)
        /* a */ /* forgefmt: disable-line */
        { b( 1 ); }
        for (uint256 i = 0; i < n; ++i)
        /* a */ // Other comments move up.
        { b( 1 ); }
    }

    function g() external
        /* a */ // forgefmt: disable-line
        { b( 1 ); }
}
";
    let expected = r"contract C {
    function f() external {
        a();
        /* a */ /* b */ // forgefmt: disable-line
        b( 1 );
        if (a) /* a */
        // forgefmt: disable-line
        { b( 1 ); }
        while (a) /* a */
        // forgefmt: disable-line
        { b( 1 ); }
        do /* a */
        // forgefmt: disable-line
        { b( 1 ); } while (a);
        for (uint256 i = 0; i < n; ++i) /* a */
        /* forgefmt: disable-line */
        { b( 1 ); }
        for (uint256 i = 0; i < n; ++i) /* a */ // Other comments move up.
        {
            b(1);
        }
    }

    function g()
        external /* a */
        // forgefmt: disable-line
    {
        b( 1 );
    }
}
";
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for wrap_comments in [false, true] {
            let config = FormatterConfig { line_length, wrap_comments, ..Default::default() };
            // This also checks the next run.
            let formatted = format(source, Path::new("test.sol"), Arc::new(config));
            assert_eof(&formatted);
        }
    }
}

#[test]
fn comments_before_disabled_statements_start_their_line() {
    let source = r"contract C {
    function f() external {
        {
            /* a */
            // forgefmt: disable-next-line
            b( 1 );
        }
        {
            /* a */ // forgefmt: disable-next-line
            b( 1 );
        }
        unchecked {
            /* a */ /* b */
            // forgefmt: disable-next-item
            b( 1 );
        }
        {
            /**
             * a
             */
            b();
        }
        { /* a */
            // forgefmt: disable-next-line
            b( 1 );
        }
        unchecked
        /* a */ // forgefmt: disable-next-line
        { b( 1 ); }
    }
}
";
    let expected = r"contract C {
    function f() external {
        {
            /* a */
            // forgefmt: disable-next-line
            b( 1 );
        }
        {
            /* a */
            // forgefmt: disable-next-line
            b( 1 );
        }
        unchecked {
            /* a */ /* b */
            // forgefmt: disable-next-item
            b( 1 );
        }
        {
            /**
             * a
             */
            b();
        }
        { /* a */
            // forgefmt: disable-next-line
            b( 1 );
        }
        unchecked /* a */
        // forgefmt: disable-next-line
        { b( 1 ); }
    }
}
";
    assert_formatted(source, expected);
    assert_formatted(expected, expected);

    for line_length in 40..=120 {
        for wrap_comments in [false, true] {
            let config = FormatterConfig { line_length, wrap_comments, ..Default::default() };
            assert_eq!(format(source, Path::new("test.sol"), Arc::new(config)), expected);
        }
    }
}

#[test]
fn moved_comments_are_measured_where_they_go() {
    let source = r#"contract C {
    function f() external {
        (bool success, bytes memory result) = target.call /* c */ {value: amount}("");
        (bool success, bytes memory result) = target.call{value /* c */ : amount}("");
        (bool success, bytes memory result) = target.call
            /* c */ (firstArgument);
        (bool success, bytes memory result) = values /* c */ [firstArgument][second];
    }
}
"#;
    for line_length in 40..=110 {
        let config = FormatterConfig { line_length, ..Default::default() };
        // This also checks the next run.
        let formatted = format(source, Path::new("test.sol"), Arc::new(config));
        assert_eof(&formatted);
    }
}

#[test]
fn chains_with_comments_beside_arguments_are_indented() {
    let source = r#"contract C {
    function f() external {
        someValue = someObject.first(/* a */ a).second(b).third;
        someValue = someObject.first(a, /* b */ b).second(c).third;
        someValue = someObject.first(a /* a */, b).third;
        someValue = someObject.first(otherFunction(/* a */ a)).third;
        someValue = someObject.first[/* i */ 0].second(/* a */ a).third;
        someValue = someObject.first({/* a */ a: 1}).second(b).third;
        someValue = someObject.first /* v */ {value: 1}(a).third;
        someObject.first.second.third /* a */ (a);
        payable(/* a */ a).first(b).second(c);
        someValue = [a, b /* b */].first(c).second;
        return someObject.first(/* a */ a).third;
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        someValue = someObject.first( /* a */
                a
            )
            .second(b)
            .third;
        someValue = someObject.first(
                a,
                /* b */
                b
            )
            .second(c)
            .third;
        someValue = someObject.first(
                a /* a */,
                b
            )
            .third;
        someValue = someObject.first(
                otherFunction( /* a */
                    a
                )
            )
            .third;
        someValue = someObject.first[/* i */ 0]
            .second( /* a */
                a
            )
            .third;
        someValue = someObject.first({ /* a */
            a: 1
        }).second(b)
            .third;
        someValue = someObject.first{ /* v */
                value: 1
            }(a)
            .third;
        someObject.first.second
            .third( /* a */
                a
            );
        payable( /* a */
                a
            )
            .first(b)
            .second(c);
        someValue = [
                a,
                b /* b */
            ]
            .first(c)
            .second;
        return someObject.first( /* a */
                a
            )
            .third;
    }
}
"#;
    assert_formatted(source, expected);
}

#[test]
fn comments_behind_long_conditions_add_no_blank_line() {
    let source = r#"contract C {
    function f() external {
        uint256 someVariable = someConditionThatFillsTheWholeLine
            // c
            ? someResult
            : otherResult;
        return someConditionThatFillsTheWholeLineBehindReturn
            /* c */
            ? someResult
            : otherResult;
    }
}
"#;
    let config = FormatterConfig { line_length: 60, ..Default::default() };
    assert_formatted_with(config, source, source);
}

#[test]
fn comments_before_declarations_add_no_blank_line() {
    let source = r#"contract C {
    /* a */ uint256 a;
    /* b */ uint256 b;
    /* c */ /* d */ event E();
    /* e */ function f() external {}
}

/* f */ /* g */ contract D {}
"#;
    let expected = r#"contract C {
    /* a */
    uint256 a;
    /* b */
    uint256 b;
    /* c */ /* d */
    event E();
    /* e */
    function f() external {}
}

/* f */ /* g */ contract D {}
"#;
    assert_formatted(source, expected);
}

#[test]
fn values_that_break_inside_are_indented_below_a_comment() {
    let source = r#"contract C {
    function f() external {
        someValue = /* a */ (first // b
            | second);
        someValue = /* a */ -(first /* b */
            + second);
        someValue[1] = /* a */ !(first
            // b
            && second);
        uint256 value = /* a */ (someFunction(first // b
        ));
        Some.Thing thing = /* a */ (first
            // b
            | second);
        someValue = /* a */ (first | second);
    }
}
"#;
    let expected = r#"contract C {
    function f() external {
        someValue = /* a */
            (first // b
                    | second);
        someValue = /* a */
            -(first /* b */
                    + second);
        someValue[1] = /* a */
            !(first
                    // b
                    && second);
        uint256 value = /* a */
            (someFunction(
                    first // b
                ));
        Some.Thing thing = /* a */
            (first
                    // b
                    | second);
        someValue = /* a */ (first | second);
    }
}
"#;
    assert_formatted(source, expected);
}
