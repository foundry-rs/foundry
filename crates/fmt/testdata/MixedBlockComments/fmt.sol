contract MixedBlockComments {
    function condition(uint256 x) external pure returns (uint256) {
        if (
            x /* First line.
              more text. */ > 0
        ) {
            return 1;
        }
        return 0;
    }

    function expression(uint256 x) external pure returns (uint256) {
        return x /* Explanation.
                 Indented detail.

                 More detail. */ + 1;
    }

    function aligned(uint256 x) external pure returns (uint256) {
        return x /* Column A.
                    Column B.
                  Column C. */ + 1;
    }

    function operandWithBreak(bool a, uint256 x, uint256 y, uint256 z)
        external
        pure
        returns (bool)
    {
        bool r = a
            && /* m1 */ x
                > y /* m2 */
                    + z;
        r = a
            && /* m1 */ /* m2 */ x
                > y // m3
                    + z;
        x += /* m1 */ h(
            x, // m2
            y
        );
        uint256 s = x
            + /* m1 */ h(
                x, // m2
                y
            );
        s += /**
              * A long doc comment with many words that cannot fit on a narrow line
              */ y;
        return r;
    }

    constructor( /* m1 */ /* m2 */ ) Base( /* m1 */ /* m2 */ ) {}

    function emptyParens( /* m1 */ /* m2 */ ) external {
        h( /* m1 */ /* m2 */ );
        h( /* m1 */ /* m2 */ /* m3 */ );
        h(
            /**
             */
        );
        emit E(
            /**
             */
        );
        h( /* a */ /**
                    */ );
        h( /* a */ /**
                    */ /* b */ );
        h( /* m1 */ /* m2
                    more text. */ );
        h( /* A long comment that takes most of a narrow line */ /* and one more that does not fit */ );
        h( /* A long comment that takes most of a narrow line */ /* and one more that does not fit */ /**
                                                                                                       */ );
        h( /* a */ /**
                    * x
                    */ /**
                        */ );
        emit E( /* m1 */ /* m2 */ );
        revert Err( /* m1 */ /* m2 */ );
        new D( /* m1 */ /* m2 */ );
        assembly {
            h( /* m1 */ /* m2 */ )
        }
    }
}

enum /* note */ AfterEnum {
    A
}

struct // note
    AfterStruct {
    uint256 a;
}

library AfterKeywords {
    using /* note */ A for /* note */ B;
    using A for // note
    B;

    event /* note */ E(uint256 a);
    error /* note */ F(uint256 a);

    function /* note */ f(
        uint256 someLongParameterName,
        uint256 anotherLongParameterName
    ) external;

    function g() external {
        assembly /* note */ {
            let a := 1
        }
        delete /* note */ a;
        delete // note
        a;
        for (;;) /* note */ {
            a++;
        }
        for (;;) // note
        {
            a++;
        }
        for (;;)
        /* first line
        second line */
        {
            a++;
        }
    }
}
