contract C {
    function someFunctionWithAnExtremelyLongNameThatForcesTheHeaderToBreakAcrossLines()
        /* @use-src 0:"input.sol", 1:"#utility.yul" */
        public {}

    function shortOne() /* c */ public {}

    function mixedThenLine()
        /* a */
        // b
        public {}

    function commentBeforeBody()
        internal
        returns (uint256 a)
    // note
    {
        a = 1;
    }

    function blockCommentBeforeBody() internal returns (uint256 a) /* note */ {
        a = 1;
    }

    function commentsBeforeBody()
        internal
        returns (uint256 a)
    // first
    // second
    {
        a = 1;
    }

    function docCommentBeforeBody()
        internal
        returns (uint256 a)
    /**
     * note
     */
    {
        a = 1;
    }

    function blockCommentsBeforeBody()
        internal
        returns (uint256 a)
    /* first */
    /* second */
    {
        a = 1;
    }

    function blockCommentAfterBrokenHeader(uint256 a, uint256 b)
        internal
        returns (uint256 c)
    /* note */
    {
        c = a + b;
    }

    function blockCommentEndsLine()
        internal
        returns (uint256 a)
    /* note */
    {
        a = 1;
    }

    function trailingAttribute()
        public // note
    {
        a = 1;
    }

    function belowAttribute()
        public
        // note
    {
        a = 1;
    }

    function betweenAttributes()
        public /* first */
        view /* second */
        /* third */
        virtual /* fourth */
    {
        a = 1;
    }

    function afterAttributeOfEmptyBody()
        public // note
    {}

    function beforeReturns() /* note */ returns (uint256 a) {
        a = 1;
    }

    function blankLines()
        public
        // note
    {
        a = 1;
    }

    function shortReturnType()
        internal
        returns (bool)
    // note
    {
        a = 1;
    }

    function droppedParentheses() internal initializer /* note */ {
        a = 1;
    }

    function withoutBody() external /* note */;

    function threeCommentsBeforeBody(uint256 a, uint256 b)
        private
        returns (bool)
    /* first */
    /* second */
    /* third */
    {
        a = 1;
    }

    function onlyComments( /* one
                           */ /* two */ )
        external
        returns (uint256 value);

    constructor(uint256 someLongParameter, uint256 anotherParameter)
        /* note */
    {
        a = 1;
    }

    constructor()
        A() // note
        B() // another note
    {
        a = 1;
    }

    constructor() {
        a = 1;
    }
}

function freeFunctionBeforeBody()
    pure
    returns (uint256 a)
// note
{
    a = 1;
}
