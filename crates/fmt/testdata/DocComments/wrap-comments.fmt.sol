// config: line_length = 40
// config: wrap_comments = true
pragma solidity ^0.8.13;

/// @title A Hello world example
contract HelloWorld {
    /// Some example struct
    struct Person {
        uint256 age;
        address wallet;
    }

    /**
     * Here's a more double asterix comment
     */
    Person public theDude;

    /// Will this long comment be wrapped
    /// leaving orphan words?
    Person public anotherDude;

    /// Constructs the dude
    /// @param age The dude's age
    constructor(uint256 age) {
        theDude = Person({
            age: age, wallet: msg.sender
        });
    }

    /**
     * @dev does nothing
     */
    function example() public {
        /**
         * Does this add a whitespace error?
         *
         * Let's find out.
         */
    }

    /**
     * @dev Calculates a rectangle's surface
     * and perimeter.
     * @param w Width of the rectangle.
     * @param h Height of the rectangle.
     * @return s The calculated surface.
     * @return p The calculated perimeter.
     */
    function rectangle(
        uint256 w,
        uint256 h
    )
        public
        pure
        returns (uint256 s, uint256 p)
    {
        s = w * h;
        p = 2 * (w + h);
    }

    /// A long doc line comment that will be
    /// wrapped
    function docLineOverflow() external {}

    /// @dev No-ops are allowed. No-ops are
    /// allowed. No-ops are allowed. No-ops
    /// are allowed. No-ops are allowed.
    /// No-ops are allowed.
    /// @dev Zero checks are not
    /// systematically performed.
    function adjacentDocTagsOverflow()
        external {}

    function docLinePostfixOverflow()
        external {}

    /// A long doc line comment that will be
    /// wrapped

    /**
     * @notice Here is my comment
     *       - item 1
     *       - item 2
     * Some equations:
     *     y = mx + b
     */
    function anotherExample() external {}

    /**
     * contract A {
     *     function foo() public {
     *         // does nothing.
     *     }
     * }
     */
    function multilineIndent() external {}

    /**
     * contract A {
     * function foo() public {
     *             // does nothing.
     *   }
     * }
     */
    function multilineMalformedIndent()
        external {}

    /**
     * contract A {
     * function
     * withALongNameThatWillCauseCommentWrap()
     * public {
     *             // does nothing.
     *   }
     * }
     */
    function malformedIndentOverflow()
        external {}

    /// @notice Adds one to the first value.
    /// @param a /* unused */ The first
    /// value.
    function lineDocWithBlockEnd(uint256 a)
        external {}

    /**
     * Reward Claim Methods *
     */
    function oneLineDocBlock() external {}

    /**
     * @notice The amount of shares
     *  that can be minted is X *
     * exchangeRate / 1e18
     * fee = a * b
     */
    function docBlockTextBeforeStar()
        external {}

    function inlineDocCommentInSignature(uint256 a)
        external /**
         * vis
         */
        returns (uint256)
    {}

    function inlineDocComments(uint256 a)
        external
        returns (
            uint256 /**
             * r
             */
        )
    {
        /**
         * @dev starts the line
         */
        a = 1;
        a += /**
             * short
             */ a;
        uint256
            /**
             * decl
             */ b = /**
         * init
         */ a;
        g( /**
             * first
             */
            a,
            b
        );
        uint256 c = // c
            /**
             * after break
             */ a;
        c = 1; /**
         * trailing
         */
        for (uint256 i; i < a; i++) 
        /**
         * loop
         */
        {
            a--;
        }
        unchecked {
            /**
             * u
             */

            a++;
        }
        unchecked {/**
             * u
             */ /* note */
            a++;
        }
        /**
         */
        a = 2;
        uint256
            /**
             * local note
             * second line
             */
            // name follows
            d = a;
        g( // args
            /**
             * first
             */ a,
            a
        );
        return /**
             * ret
             */ a;
    }
}

/**
 * contract A {
 *     function foo() public {
 *         // does nothing.
 *     }
 * }
 */
function freeFloatingMultilineIndent() {}
