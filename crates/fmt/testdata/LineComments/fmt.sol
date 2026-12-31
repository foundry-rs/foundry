contract LineComments {
    mapping(
        address account // Account key.
            => uint256 balance
    ) named;
    mapping(
        address // Unnamed key.
            => uint256
    ) unnamed;
    mapping(
        address // Value type.
            => uint256
    ) afterArrow;
    mapping(
        address
            => mapping(
            uint256 id // Nested key.
                => uint256
        )
    ) nested;
    mapping(address /* Block key. */ => uint256) blockComment;

    function tuples() external pure returns (uint256 x, uint256 y) {
        (
            // Omitted first result.
            ,
            x
        ) = (1, 2);
        (
            x,
            // Omitted middle result.
            ,
            y
        ) = (1, 2, 3);
        (
            x,
            // Consecutive omissions.
            ,,
            y
        ) = (1, 2, 3, 4);
        (
            x,
            // Omitted last result.
        ) = (1, 2);
        (/* Block omission. */, x) = (1, 2);
    }
}

interface OneLineInterface {
    function a() external;
    function b() external;
} // Interface.

struct OneLineStruct {
    uint256 slot0;
    uint256 slot1;
} // Struct.
enum OneLineEnum {
    A,
    B
} // Enum.

contract OneLineBlocks {
    uint256 a;
    uint256 b; // Second variable.

    modifier m() {
        _;
    } // Modifier.

    function statements() public {
        a();
        b(); // Second statement.
        a();
        /* First statement. */
        b(); // Second statement.
        {
            a();
            b();
        } // Block.
        unchecked {
            a();
        } // Unchecked.
        if (c) {
            a();
            b();
        } // If.
        if (c) {
            a();
            b();
        } else {
            b();
            a();
        } // Else.
        for (;;) {
            a();
            b();
        } // For.
        while (c) {
            a();
            b();
        } // While.
        do {
            a();
        } while (c); // Do while.
        try this.f() {
            a();
        } catch {
            b();
        } // Try.
        try this.f() { // Success.
            a();
        } catch { // Failure.
            b();
        }
    } // Function.

    function yul() public {
        assembly {
            a()
            b() // Second Yul statement.
            {
                a()
                b()
            } // Yul block.
            if c { a() } // Yul if.
            for {} c {} { a() } // Yul for.
            for {} byte(n, s) { n := add(n, 1) } {} // Empty Yul for.
            switch c
            case 0 { a() }
            default { b() } // Yul switch.
            switch c // Yul selector.
            case 0 { a() } // First case.
            default { b() }
            switch x
            case 0 { if y {} }
            default {} // Behind a nested statement.
            switch x
            case 0 {}
            default { if y {} } // In the last case.
            for {} lt(i, n) {} { for {} x {} {} } // In a nested loop.
            for {} x {} { if y {} } // In the body.
            for {} x { if y {} } {} // In the step.
        }
    }
}
