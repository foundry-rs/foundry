// config: line_length = 60
contract MethodChainCallOptions {
    function formatCallOptions() external {
        target{value: amount}(shortArg)
            .firstLongMethod()
            .secondLongMethod();
    }

    function formatOverflowingCallOptions() external {
        target{
                value: v
            }(
                firstExtremelyLongArgument,
                secondExtremelyLongArgument
            )
            .firstLongMethod()
            .secondLongMethod();
    }

    // The line comment must not swallow the arguments.
    function commentsBeforeArgs() external {
        target.call{value: v}( /* block */ // line
            first, second
        );
        target.call{value: v}( /* first */ /* second */ // line
            first
        );
        target.call{value: v}( /* first */ /* second */
            first, second
        );
        target.call{value: v}( // line
            // another line
            first, second
        );
    }
}
