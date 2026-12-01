// config: docs_style = "line"
// config: line_length = 80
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
}
