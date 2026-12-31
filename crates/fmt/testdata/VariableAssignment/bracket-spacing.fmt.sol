// config: bracket_spacing = true
contract TestContract {
    function aLongerTestFunctionName(uint256 input)
        public
        view
        returns (uint256 num)
    {
        (, uint256 second) = (1, 2);
        (uint256 listItem001) = 1;
        (uint256 listItem002, uint256 listItem003) = (10, 20);
        (uint256 listItem004, uint256 listItem005, uint256 listItem006) =
            (10, 20, 30);
        (
            uint256 listItem007,
            uint256 listItem008,
            uint256 listItem009,
            uint256 listItem010
        ) = (10, 20, 30, 40);
        return 1;
    }

    function test() external {
        uint256 value = map[key];
        uint256 allowed = allowance[from][msg.sender];
        allowance[from][msg.sender] = allowed;
    }

    function test_longAssignements() public {
        string[] memory inputs = new string[](3);
        inputs[0] = "bash";
        inputs[1] = "-c";
        inputs[2] =
            "echo -n 0x0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000966666920776f726b730000000000000000000000000000000000000000000000";
    }

    function test_stringConcatenation() public {
        string memory strConcat = "0," "11579208923731619542357098500868790785,"
            "0x0000000000000000000000000000000000000000000000000000000000000000,"
            "0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
    }

    // https://github.com/foundry-rs/foundry/issues/12254
    function test_longIndexedCall() {
        bytes memory message = mailboxes[destinationDomain].buildMessage(
            originDomain,
            bytes32(0),
            address(inbox).toBytes32(),
            abi.encode(orderId, bytes32(0), address(0))
        );
        // should have identicall behavior when call of the same size without indexing
        bytes memory message = mailboxes_destinationDomains.buildMessage(
            originDomain,
            bytes32(0),
            address(inbox).toBytes32(),
            abi.encode(orderId, bytes32(0), address(0))
        );
    }

    // https://github.com/foundry-rs/foundry/issues/12322
    function test_longComplexBinExpr() {
        vars.previousTotalDebt = getDescaledAmount(
            flow.getSnapshotDebtScaled(streamId),
            flow.getTokenDecimals(streamId)
        ) + vars.previousOngoingDebtScaled;

        vars.previousTotalDebt = vars.reallyLongVarThatCausesALineBreak
            + vars.previousOngoingDebtScaled;

        vars.previousTotalDebt = vars.reallyLongVarThatCausesALineBreak()
            .previousOngoingDebtScaled();
    }
}

contract CommentsAfterEquals {
    uint256 constant A =
        // isolated
        1;
    bytes32 constant B = // trailing
        keccak256("foo") & ~bytes32(uint256(0xff));

    function assignments() public {
        a =
            // isolated
            b;
        a =
            // isolated
            b + c;
        a = // trailing
            b + c;
        a = // trailing
            // isolated
            foo(b);
        a =
            // isolated
            /* mixed */ foo(b);
        a = /* mixed */ foo(b);
        a =
            // forgefmt: disable-next-line
            b   +   c;
        a =
            // wide sum
            (someFirstOperand & 0x00FF00FF00FF00FF00FF00FF)
                | (someSecondOperand << 8);
        a = // wide call
            someFunctionWithALongName(
                firstArgument, secondArgument, thirdArgument
            );
        a =
            // strings
            "foo" "bar";
        a =
            // ternary
            b ? c : d;
        (a, b) =
            // tuple
            foo(b, c);
    }

    function declarations() public {
        uint256 a =
            // isolated
            b;
        uint256 a = // trailing
            b + c;
        S memory a =
            // isolated
            S({ a: 1, b: 2 });
        (uint256 a, uint256 b) =
            // isolated
            foo(c);
        (uint256 a, uint256 b) = // trailing
            foo(c);
        (uint256 a, uint256 b) = /* mixed */ foo(c);
        (
            uint256 a,
            uint256 b /* inside */
        ) = /* wide call */ someFunctionWithALongName(firstArgument, second);
    }

    function commentsInParentheses() public {
        uint256 a = (
            b * c // trailing
        );
        a = (
            // leading
            (b * c) / d
        );
        (gcd, remainder) = (
            // first
            remainder,
            // second
            gcd - remainder * quotient
        );
        a = (
            b * c /* mixed */
        );
        (a, b) =
        ( /* mixed */
            c // inside of an item
                .d,
            e
        );
    }
}
