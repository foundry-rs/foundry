// forgefmt: disable-next-line
pragma    solidity     ^0.5.2;

pragma solidity ^0.5.2;

import {
    symbol1 as alias1,
    symbol2 as alias2,
    symbol3 as alias3,
    symbol4
} from "File2.sol";

// comment before the directive
// forgefmt: disable-next-line
import {symbol1 as alias1, symbol2 as alias2, symbol3 as alias3, symbol4} from 'File2.sol';

enum States {
    State1,
    State2,
    State3,
    State4,
    State5,
    State6,
    State7,
    State8,
    State9
}

// forgefmt: disable-next-line
enum States { State1, State2, State3, State4, State5, State6, State7, State8, State9 }

// forgefmt: disable-next-line
bytes32 constant BYTES = 0x035aff83d86937d35b32e04f0ddc6ff469290eef2f1b692d8a815c89404d4749;

// forgefmt: disable-start

// comment1


// comment2
/* comment 3 */ /*
    comment4
     */ // comment 5


/// Doccomment 1
    /// Doccomment 2

/**
     * docccoment 3
  */


// forgefmt: disable-end

// forgefmt: disable-start

function test1() {}

function test2() {}

// forgefmt: disable-end

contract Constructors is Ownable, Changeable {
    //forgefmt: disable-next-item
    function Constructors(variable1) public Changeable(variable1) Ownable() onlyOwner {
    }

    //forgefmt: disable-next-item
    constructor(variable1, variable2, variable3, variable4, variable5, variable6, variable7) public Changeable(variable1, variable2, variable3, variable4, variable5, variable6, variable7) Ownable() onlyOwner {}
}

function test() {
    uint256 pi_approx = 666 / 212;
    uint256 pi_approx = /* forgefmt: disable-start */ 666    /    212; /* forgefmt: disable-end */

    // forgefmt: disable-next-item
    uint256 pi_approx = 666 /
        212;

    uint256 test_postfix = 1; // forgefmt: disable-start
                              // comment1
                              // comment2
                              // comment3
                              // forgefmt: disable-end
}

// forgefmt: disable-next-item
function testFunc(uint256   num, bytes32 data  ,    address receiver)
    public payable    attr1   Cool( "hello"   ) {}

function testAttrs(uint256 num, bytes32 data, address receiver)
    // forgefmt: disable-next-line
    public payable    attr1   Cool( "hello"   ) {}

// forgefmt: disable-next-line
function testParams(uint256   num, bytes32 data  ,    address receiver)
    public
    payable
    attr1
    Cool("hello")
{}

function testDoWhile() external {
    //forgefmt: disable-start
    uint256 i;
    do { "test"; } while (i != 0);

    do
    {}
    while
    (
i != 0);

    bool someVeryVeryLongCondition;
    do { "test"; } while(
        someVeryVeryLongCondition && !someVeryVeryLongCondition &&
!someVeryVeryLongCondition &&
someVeryVeryLongCondition);

    do i++; while(i < 10);

    do do i++; while (i < 30); while(i < 20);
    //forgefmt: disable-end
}

function forStatement() {
    //forgefmt: disable-start
        for
    (uint256 i1
        ; i1 < 10;      i1++)
    {
             i1++;
            }

        uint256 i2;
        for(++i2;i2<10;i2++)

        {}

        uint256 veryLongVariableName = 1000;
        for ( uint256 i3; i3 < 10
        && veryLongVariableName>999 &&      veryLongVariableName< 1001
        ; i3++)
        { i3 ++ ; }

        for (type(uint256).min;;) {}

        for (;;) { "test" ; }

        for (uint256 i4; i4< 10; i4++) i4++;

        for (uint256 i5; ;)
            for (uint256 i6 = 10; i6 > i5; i6--)
                i5++;
    //forgefmt: disable-end
}

function callArgTest() {
    //forgefmt: disable-start
        target.run{ gas: gasleft(), value: 1 wei };

        target.run{gas:1,value:0x00}();

        target.run{
                gas : 1000,
        value: 1 ether
        } ();

        target.run{  gas: estimate(),
    value: value(1) }();

        target.run { value:
        value(1 ether), gas: veryAndVeryLongNameOfSomeGasEstimateFunction() } ();

        target.run /* comment 1 */ { value: /* comment2 */ 1 };

        target.run { /* comment3 */ value: 1, // comment4
        gas: gasleft()};

        target.run {
            // comment5
            value: 1,
            // comment6
            gas: gasleft()};
    //forgefmt: disable-end
}

function ifTest() {
    // forgefmt: disable-start
    if (condition)
            execute();
        else
            executeElse();
    // forgefmt: disable-end

    /* forgefmt: disable-next-line */
    if (condition   &&   anotherLongCondition ) {
        execute();
    }
}

function yulTest() {
    // forgefmt: disable-start
        assembly {
            let payloadSize := sub(calldatasize(), 4)
            calldatacopy(0, 4, payloadSize)
            mstore(payloadSize, shl(96, caller()))

            let result :=
                delegatecall(gas(), moduleImpl, 0, add(payloadSize, 20), 0, 0)

            returndatacopy(0, 0, returndatasize())

            switch result
            case 0 { revert(0, returndatasize()) }
            default { return(0, returndatasize()) }
        }
    // forgefmt: disable-end
}

function literalTest() {
    // forgefmt: disable-start

        true;
            0x123_456;
        .1;
    "foobar";
            hex"001122FF";
        0xc02aaa39b223Fe8D0A0e5C4F27ead9083c756Cc2;
    // forgefmt: disable-end

    // forgefmt: disable-next-line
    bytes memory bytecode =
        hex"ff";
}

function returnTest() {
    // forgefmt: disable-start
        if (val == 0) {
        return // return single 1
        0x00;
        }

        if (val == 1) { return
        1; }

        if (val == 2) {
                return 3
                -
                    1;
        }

        if (val == 4) {
            /* return single 2 */ return 2** // return single 3
            3 // return single 4
            ;
        }

        return  value(); // return single 5
            return  ;
            return /* return mul 4 */
            (
                987654321, 1234567890,/* return mul 5 */ false);
    // forgefmt: disable-end
}

function namedFuncCall() {
    // forgefmt: disable-start
        SimpleStruct memory simple = SimpleStruct({ val: 0 });

        ComplexStruct memory complex = ComplexStruct({ val: 1, anotherVal: 2, flag: true, timestamp: block.timestamp });

        StructWithAVeryLongNameThatExceedsMaximumLengthThatIsAllowedForFormatting memory long = StructWithAVeryLongNameThatExceedsMaximumLengthThatIsAllowedForFormatting({ whyNameSoLong: "dunno" });

        SimpleStruct memory simple2 = SimpleStruct(
    { // comment1
        /* comment2 */ val : /* comment3 */ 0

    }
        );
    // forgefmt: disable-end
}

function revertTest() {
    // forgefmt: disable-start
        revert ({ });

        revert EmptyError({});

        revert SimpleError({ val: 0 });

        revert ComplexError(
            {
                val: 0,
                    ts: block.timestamp,
                        message: "some reason"
            });

        revert SomeVeryVeryVeryLongErrorNameWithNamedArgumentsThatExceedsMaximumLength({ val: 0, ts: 0x00, message: "something unpredictable happened that caused execution to revert"});

        revert // comment1
        ({});
    // forgefmt: disable-end
}

function testTernary() {
    // forgefmt: disable-start
        bool condition;
        bool someVeryVeryLongConditionUsedInTheTernaryExpression;

        condition ? 0 : 1;

        someVeryVeryLongConditionUsedInTheTernaryExpression ? 1234567890 : 987654321;

        condition /* comment1 */ ? /* comment2 */ 1001 /* comment3 */ : /* comment4 */ 2002;

        // comment5
        someVeryVeryLongConditionUsedInTheTernaryExpression ? 1
        // comment6
        :
        // comment7
        0; // comment8
    // forgefmt: disable-end
}

function thisTest() {
    // forgefmt: disable-start
        this.someFunc();
        this.someVeryVeryVeryLongVariableNameThatWillBeAccessedByThisKeyword();
        this // comment1
            .someVeryVeryVeryLongVariableNameThatWillBeAccessedByThisKeyword();
        address(this).balance;

        address thisAddress = address(
            // comment2
             /* comment3 */ this // comment 4
        );
    // forgefmt: disable-end
}

function tryTest() {
    // forgefmt: disable-start
        try unknown.empty() {} catch {}

        try unknown.lookup() returns (uint256) {} catch Error(string memory) {}

        try unknown.lookup() returns (uint256) {} catch Error(string memory) {} catch (bytes memory) {}

    try unknown
        .lookup() returns   (uint256
                ) {
                } catch ( bytes  memory ){}

        try unknown.empty() {
            unknown.doSomething();
        } catch {
            unknown.handleError();
        }

        try unknown.empty() {
            unknown.doSomething();
        } catch Error(string memory) {}
        catch Panic(uint) {}
        catch {
            unknown.handleError();
        }

        try unknown.lookupMultipleValues() returns (uint256, uint256, uint256, uint256, uint256) {} catch Error(string memory) {} catch {}

        try unknown.lookupMultipleValues() returns (uint256, uint256, uint256, uint256, uint256) {
            unknown.doSomething();
        }
        catch Error(string memory) {
             unknown.handleError();
        }
        catch {}
    // forgefmt: disable-end
}

function testArray() {
    // forgefmt: disable-start
        msg.data[
            // comment1
            4:];
        msg.data[
            : /* comment2 */ msg.data.length // comment3
            ];
        msg.data[
        // comment4
        4 // comment5
        :msg.data.length /* comment6 */];
    // forgefmt: disable-end
}

function testUnit() {
    // forgefmt: disable-start
        uint256 timestamp;
        timestamp = 1 seconds;
        timestamp = 1 minutes;
        timestamp = 1 hours;
        timestamp = 1 days;
        timestamp = 1 weeks;

        uint256 value;
        value = 1 wei;
        value = 1 gwei;
        value = 1 ether;

        uint256 someVeryVeryVeryLongVariableNameForTheMultiplierForEtherValue;

        value =  someVeryVeryVeryLongVariableNameForTheMultiplierForEtherValue * 1 /* comment1 */ ether; // comment2

        value = 1 // comment3
        // comment4
        ether; // comment5
    // forgefmt: disable-end
}

contract UsingExampleContract {
    // forgefmt: disable-start
    using  UsingExampleLibrary      for   *  ;
        using UsingExampleLibrary for uint;
    using Example.UsingExampleLibrary  for  uint;
            using { M.g, M.f} for uint;
    using UsingExampleLibrary for   uint  global;
    using { These, Are, MultipleLibraries, ThatNeedToBePut, OnSeparateLines } for uint;
    using { This.isareally.longmember.access.expression.that.needs.to.besplit.into.lines } for uint;
    // forgefmt: disable-end
}

function testAssignment() {
    // forgefmt: disable-start
        (, uint256 second) = (1, 2);
        (uint256 listItem001) = 1;
        (uint256 listItem002, uint256 listItem003) = (10, 20);
        (uint256 listItem004, uint256 listItem005, uint256 listItem006) =
            (10, 20, 30);
    // forgefmt: disable-end
}

function testWhile() {
    // forgefmt: disable-start
        uint256 i1;
            while (  i1 <  10 ) {
            i1++;
        }

        while (i1<10) i1++;

        while (i1<10)
            while (i1<10)
                i1++;

         uint256 i2;
        while ( i2   < 10) { i2++; }

        uint256 i3; while (
            i3 < 10
        ) { i3++; }

        uint256 i4; while (i4 < 10)

        { i4 ++ ;}

        uint256 someLongVariableName;
        while (
            someLongVariableName < 10 && someLongVariableName < 11 && someLongVariableName < 12
        ) { someLongVariableName ++; } someLongVariableName++;
    // forgefmt: disable-end
}

function testLine() {}
function   /* forgefmt: disable-line */ testLine(   ) { }
function testLine() {}
function   testLine(   ) { }  // forgefmt: disable-line

// forgefmt: disable-start

    type Hello is uint256;

error
  TopLevelCustomError();
  error TopLevelCustomErrorWithArg(uint    x)  ;
error TopLevelCustomErrorArgWithoutName  (string);

    event Event1(uint256 indexed a, uint256 indexed a, uint256 indexed a, uint256 indexed a, uint256 indexed a, uint256 indexed a, uint256 indexed a, uint256 indexed a, uint256 indexed a, uint256 indexed a);

// forgefmt: disable-end

function setNumber(uint256 newNumber /* param1 */, uint256 sjdfasdfasdfasdfasfsdfsadfasdfasdfasdfsadjfkhasdfljkahsdfkjasdkfhsaf /* param2 */) public view returns (bool,bool) { /* inline*/ number1 = newNumber1; // forgefmt: disable-line
    number = newNumber;
    return (true, true);
}

function setNumber1(uint256 newNumber /* param1 */, uint256 sjdfasdfasdfasdfasfsdfsadfasdfasdfasdfsadjfkhasdfljkahsdfkjasdkfhsaf /* param2 */) public view returns (bool,bool) { /* inline*/ number1 = newNumber1; // forgefmt: disable-line
}

// forgefmt: disable-next-line
function setNumber1(uint256 newNumber , uint256 sjdfasdfasdfasdfasfsdfsadfasdfasdfasdfsadjfkhasdfljkahsdfkjasdkfhsaf) public view returns (bool,bool) { number1 = newNumber1;
}

function setNumber(uint256 newNumber, uint256 sjdfasdfasdfasdfasfsdfsadfasdfasdfasdfsadjfkhasdfljkahsdfkjasdkfhsaf) public { // forgefmt: disable-line
    number = newNumber;
    number1 =   newNumber1; // forgefmt: disable-line
}

// forgefmt: disable-start
contract  DisabledItemA {}
contract  DisabledItemB {}

contract  DisabledItemC {}
// forgefmt: disable-end
contract EnabledAfterDisabled {
    uint256 number;
}

contract DisabledMemberSeparation {
    // forgefmt: disable-start
    function  first() public { number  = 1; }
    function  second() public { number  = 2; }
    // forgefmt: disable-end
    function third() public {
        number = 3;
    }
}

contract TrailingDisableStart {
    uint256 x;
} // forgefmt: disable-start
contract  DisabledSuffix {}
// forgefmt: disable-end

contract InlineTrailingDisableStart {
    uint256 y;
} // forgefmt: disable-start
contract  DisabledSuffix2 {}
// forgefmt: disable-end

struct StructTrailingDisableStart {
    uint256 a;
} // forgefmt: disable-start
contract  DisabledSuffix3 {}
// forgefmt: disable-end

contract IsolationBefore {}

contract  IsolationDisabledLine {} // forgefmt: disable-line

function disableStartAfterStatement(string[2][] memory rpcs) {
    for (uint256 i = 0; i < rpcs.length; i++) {
        (string memory name, string memory rpcUrl) = (rpcs[i][0], rpcs[i][1]);
        // forgefmt: disable-start
        if (isEqual(name, "anvil")) x = rpcUrl;
        else if (isEqual(name, "hardhat")) y = rpcUrl;
        // forgefmt: disable-end
    }
}

function adjacentDisabledComments() {
    uint256   a=1; // forgefmt: disable-line
    // forgefmt: disable-next-line
    uint256   b   =   2;
    /* forgefmt: disable-start */
    uint256   c   =   3;
    /* forgefmt: disable-end */
    uint256 d = 4;
}

function disabledFirstLineInIfBody(bool a) {
    if (a) {
        x  =  1; // forgefmt: disable-line
        y = 2;
    } else if (a) {
        x  =  2; // forgefmt: disable-line
    } else {
        x  =  3; // forgefmt: disable-line
    }
    if (a)
        x  =  1; // forgefmt: disable-line
    if (a) // forgefmt: disable-next-line
    {
        x = 1;
    }
    while (a) // forgefmt: disable-start
    {
        x  =  1;
        // forgefmt: disable-end
    }
}

function mixedCommentOnDisabledLine() {
    uint256 a = 1; // note
    /* c */ uint256   x  =  1; // forgefmt: disable-line
}

function mixedCommentFirstInBlock() {
    {
        /* c */ uint256   x  =  1; // forgefmt: disable-line
    }
}

function mixedCommentContinuesExpression() {
    foo(a,
        /* c */ b); // forgefmt: disable-line
    uint256 x = a +
        /* c */ b; // forgefmt: disable-line
}

function mixedCommentBeforeDirectiveInBlock(uint256 x) {
    while (
        x > 0
    ) {/* before */ /* forgefmt: disable-next-line */
        x  =  x-1;
    }
}

contract MultipleItemsOnDisabledLine {
    uint256 b = 1; uint256   y  =  1; // forgefmt: disable-line
    uint256 c = 1; /* d */ uint256   x  =  1; // forgefmt: disable-line
    uint256 d = 1; function f() public {} // forgefmt: disable-line
    uint256 z = 2;
}

function multipleStatementsOnDisabledLine() {
    uint256 b = 1; uint256   y  =  1; // forgefmt: disable-line
    a = 1; b  =  2; // forgefmt: disable-line
    uint256 z = 2;
}

function mixedCommentAfterStatement() {
    uint256 a = 1;
    /* c */ uint256   x  =  1; // forgefmt: disable-line
    uint256 b = 1; /* n */
    /* c */ uint256   y  =  1; // forgefmt: disable-line
    {
        uint256 c = 1;
        /* c */ uint256   z  =  1; // forgefmt: disable-line
    }
}

function mixedCommentFirstInBody() {
    /* c */ uint256   x  =  1; // forgefmt: disable-line
    for (;;) {
        /* c */ uint256   y  =  1; // forgefmt: disable-line
    }
}

function mixedCommentAfterDisableComment() {
    uint256 a = 1; // forgefmt: disable-next-line
    /* c */ uint256   x  =  1;
    uint256 b = 2;
}

function mixedCommentInOpenDisabledRegion(I c) {
    try c.g() { // forgefmt: disable-start
        /* c */ uint x  =  1;
        // forgefmt: disable-end
    } catch {}
}

contract DisabledLineKeepsIndent {
    /// @notice The owner.
    address   public owner; // forgefmt: disable-line

    // a comment
    uint256   a; // forgefmt: disable-line
    uint256 b;
    uint256   c; // forgefmt: disable-line

    function f() external {
        // a comment
        g(  ); // forgefmt: disable-line
    }
}

contract LeadInForDisabledLineAfterBlankLine {
    function f()
        internal
        returns (uint256)
    // note
    {}
}

contract DisabledLineAfterBlankLine {} // forgefmt: disable-line

contract BlankLineBeforeDisabledLine {
    uint256 a;

    uint256   b; // forgefmt: disable-line

    function f() public {
        g(  ); // forgefmt: disable-line
        g();

        g(  ); // forgefmt: disable-line
        // comment

        g(  ); // forgefmt: disable-line
        assembly {
            g()

            g(  ) // forgefmt: disable-line
        }
    }

    function   h(  ) public {} // forgefmt: disable-line

    function   i(  ) public { // forgefmt: disable-line
        g();

        { // forgefmt: disable-line
            g();
        }

        g(  ); // forgefmt: disable-line
        { // forgefmt: disable-line
            g();
        }

        // forgefmt: disable-next-line
        {   g(  );
            g();
        }
    }

    struct   S { // forgefmt: disable-line
        uint256 a;

        uint256   b; // forgefmt: disable-line
    }
}

contract DisabledLineAfterBlock {
    function f() public returns (uint256) {
        for (uint256 i; i < 1; i++) {
            g();
        }
        g(  ); // forgefmt: disable-line
        if (a) {
            g();
        } else {
            g();
        }
        // forgefmt: disable-next-line
        g(  );
        assembly {
            if a {
                g()
            }
            g(  ) // forgefmt: disable-line
        }
        return   1; // forgefmt: disable-line
    }
}

contract DisabledClosingLines {
    function f() public {
        if (a) {
            g();
            // forgefmt: disable-next-line
        } else if (b   == c) {
            g();
        }
        for (uint256 i; i < 1; i++) {
            g();
            // forgefmt: disable-next-line
          } // note
        {
            // forgefmt: disable-next-line
          } // note
        {
            // note
            // forgefmt: disable-next-line
          } // note
        assembly {
            if a {
                g()
                // forgefmt: disable-next-line
              } // note
            g()
            // forgefmt: disable-next-line
          } // note
        g();
        // forgefmt: disable-next-line
      } // note

    struct S {
        uint256 a;
        // forgefmt: disable-next-line
      } // note

    enum E {
        A
        // forgefmt: disable-next-line
      } // note

    uint256 a;
    // forgefmt: disable-next-line
  } // note

contract AdjacentDisabledLines {
    function f() public {
        // forgefmt: disable-next-line
        g(  );
        (   uint256   a, // forgefmt: disable-line
            uint256 b
        ) = g();
        // forgefmt: disable-next-line
        g(  );
        uint256   c   =   a // forgefmt: disable-line
            +   b;
        // forgefmt: disable-next-line
        g(  );
        g(   a, // forgefmt: disable-line
            b
        );
        if (a) {
            g();
        }
        g(   a, // forgefmt: disable-line
            b
        );
        // forgefmt: disable-next-line
        g(  );
        return   a // forgefmt: disable-line
            +   b;
    }
}

struct   DisabledHead { // forgefmt: disable-line
    uint256 a;
    address   maker; // forgefmt: disable-line
    // forgefmt: disable-next-line
    uint256   b;
    uint256 c;
    mapping(address =>   bool) d; uint256   e;   // forgefmt: disable-line
}

struct PartlyDisabledHead // forgefmt: disable-line
{
    uint256 a;
}

enum   DisabledHead { // forgefmt: disable-line
    A  , // forgefmt: disable-line
    B,
    // forgefmt: disable-next-line
    C  ,
    D,
    E,   F, // forgefmt: disable-line
    G   // forgefmt: disable-line
}

contract   DisabledHead   is A,B { // forgefmt: disable-line
    uint256 a;

    function f() public {
        S({
            a:   a, // forgefmt: disable-line
            b: b,
            // forgefmt: disable-next-line
            c:   c,
            d:   g( // forgefmt: disable-line
                1,
                2
            ),
            e:   e // forgefmt: disable-line
        });
    }
}

contract PartlyDisabledHead is
    A,
    B,C // forgefmt: disable-line
{
    uint256 a;
}

library
// forgefmt: disable-next-line
  PartlyDisabledHead   {
    uint256 constant a = 1;
}

contract PartlyDisabledVariable {
    uint256   constant // forgefmt: disable-line
        a   =   1;
    uint256   override // forgefmt: disable-line
        b   =   2;
    uint256   override   c   = // forgefmt: disable-line
        3  ;
    uint256   public   override( A,B ) // forgefmt: disable-line
        d;

    function f() public {
        uint256[]   memory // forgefmt: disable-line
            e   =   g(  );
        // forgefmt: disable-next-line
        uint256   h
            =   g(  );
    }
}

contract DisabledChainLinks {
    function f() public {
        a = b
            // forgefmt: disable-next-line
            .first(  1)
            .second( 2);
        a = b.first( 1)
            .second(  2) // forgefmt: disable-line
            .third( 3);
        a = b
            // forgefmt: disable-next-line
            .c  .d;
        b
            .first{value:   1}(  1) // forgefmt: disable-line
            .second( 2);
    }
}

contract DisabledLists {
    function f() public {
        g(
            a( 1)
            // forgefmt: disable-next-line
            , b   + 1
        );
        g(
            a( 1)
            , b   + 1 // forgefmt: disable-line
        );
        g(a(  1) /* comment */ , b   + 1, // forgefmt: disable-line
            c + 1
        );
        g({a: h(1,  2, 3), // forgefmt: disable-line
            b: c
        });
        g({ // forgefmt: disable-line
            a: 1
        });
        g(   a,   b, // forgefmt: disable-line
            c + 1
        );
        g(a + 1,
            b,   c   ); // forgefmt: disable-line
        return   abi.encode(a,   b, // forgefmt: disable-line
            c + 1
        );
        uint256[3]   memory   d = [a,   b, // forgefmt: disable-line
            c + 1
        ];
        (   uint256   e, // forgefmt: disable-line
            uint256 f
        ) = g();
        (   // forgefmt: disable-line
            e, f
        ) = g();
        g(
            a,
            new   A(   b, // forgefmt: disable-line
                c),
            payable // forgefmt: disable-line
                (a),
            "a"   "b" // forgefmt: disable-line
                "c",
            a[b   : // forgefmt: disable-line
                c]
        );
    }

    function   g(uint256   a,   uint256   b, // forgefmt: disable-line
        uint256 c
    )
        public;

    function h() public {
        g
        // forgefmt: disable-next-line
            (a,   b,   c);
        g
        // forgefmt: disable-next-line
            {value:   1}(  a );
        revert   E
        // forgefmt: disable-next-line
            (  );
    }
}

event   DisabledLine( // forgefmt: disable-line
    uint256 a
);

error   DisabledLine( // forgefmt: disable-line
    uint256 a
);

contract DisabledParameters {
    function f(
        uint256 a,
        uint256   b, // forgefmt: disable-line
        uint256 c,
        uint256   d // forgefmt: disable-line
    )
        public
    {
        (
            uint256 e,
            uint256   f, // forgefmt: disable-line
            uint256 g
        ) = h();
    }

    event E(
        uint256 a,
        uint256   b // forgefmt: disable-line
    );
}

type   DisabledLine // forgefmt: disable-line
    is   uint256;

pragma   abicoder
    v2   ; // forgefmt: disable-line

import {
    A,
    B   , // forgefmt: disable-line
    C
}   from   'File2.sol';
import   *   as   D // forgefmt: disable-line
    from   'File2.sol';

using {
    a,
    // forgefmt: disable-next-line
    b   as   +
}   for   DisabledLine   global;
using   a // forgefmt: disable-line
    for   DisabledLine;

contract DisabledYulHeads {
    function f() public {
        assembly {
            if   lt(a,b)   { // forgefmt: disable-line
                c()
            }
            // forgefmt: disable-next-line
            if   lt(a,b)   {
                c()
            }
            for   { let i := 0 }   lt(i,10)   { i := add(i,1) }   { // forgefmt: disable-line
                c()
            }
            for {
                let i := add(0,1) // forgefmt: disable-line
            } lt(i, 10) { i := add(i, 1) } {
                c()
            }
            switch   x // forgefmt: disable-line
            case   0   { // forgefmt: disable-line
                c()
            }
            case   1   { c(  ) } // forgefmt: disable-line
            case 2 { c() }
            // forgefmt: disable-next-line
            default   {
                c()
            }
            function   d(a,b)   ->   e   { // forgefmt: disable-line
                c()
            }
            let   x   :=   c( // forgefmt: disable-line
                1,
                2
            )
            x   :=   c( // forgefmt: disable-line
                1,
                2
            )
            // forgefmt: disable-next-line
            {
                c()
            }
        }
        assembly ("memory-safe") {
            a   :=   c(  b) // forgefmt: disable-line
            a, b :=
                c(
                1,   2, // forgefmt: disable-line
                    3
                )
        }

        assembly   { // forgefmt: disable-line
            a := b
        }
    }
}

contract DisabledTryClauses {
    function f() external {
        try this.a()   { // forgefmt: disable-line
            b();
        } catch   Error(string   memory)   { // forgefmt: disable-line
            b();
        } catch   { // forgefmt: disable-line
            b();
        }
        try this.a() returns (uint   x)   { // forgefmt: disable-line
            b();
        }
        // forgefmt: disable-next-line
        catch   (bytes   memory)   {
            b();
        }
        try this.a() {}
            // forgefmt: disable-next-line
        catch   (bytes   memory)   {   }
    }

    function disabledBodies() public {
        try a.b() returns (address b) {
            c   =   b; // forgefmt: disable-line
        } catch {}
        try a.b() returns (address b) {
            c = b;
            c   =   b; // forgefmt: disable-line
        } catch (bytes memory) {
            d(  ); // forgefmt: disable-line
        } catch {
            // forgefmt: disable-next-line
            d(  );
        }
    }

    function disabledArguments() public {
        try a.b( // forgefmt: disable-next-line
            c,   d) {} catch {}
        try a.b{value: c}( // note
            d,   e) {   } catch {} // forgefmt: disable-line
    }

    function closingLines() public {
        try a.b() {
            c += 1;
            // forgefmt: disable-next-line
        } catch Error(string   memory   reason) {
            c += 1;
            // forgefmt: disable-next-line
          } // note
    }
}

contract DisabledCommentsBeforeArgs {
    function f() public {
        a.b{ value: c }( // forgefmt: disable-line
            d + 1, e
        );
        a.b{ value: c }( // forgefmt: disable-line
            // note
            d + 1, e
        );
        a.b{value: c}(/* note */ // forgefmt: disable-line
            d + 1, e
        );
        a.b{value: c}( // note
            // forgefmt: disable-next-line
            d   + 1, e);
        a.b{value: c}(
            // forgefmt: disable-next-line
            /* note */ d   + 1, e);
        a(
            // forgefmt: disable-next-line
            /* note */ d   + 1, e);
    }
}
