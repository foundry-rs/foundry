contract YulInlineBlock {
    function switchStmt() external view {
        assembly {
            switch 0
            case 0 {}
            default {}
        }
    }

    function forStmt() external view {
        assembly {
            for {} 1 { pop(sload(0)) } {
                break
                continue
            }
        }
    }

    function nestedIfWithTwoStmts() external view {
        assembly {
            if 1 {
                pop(sload(0))
                pop(sload(1))
            }
        }
    }

    function stillInlined() external view {
        assembly { pop(sload(0)) }
    }

    function ifStillInlined() external view {
        assembly { if 1 { pop(sload(0)) } }
    }
}

contract CommentsAroundInlineBlocks {
    function test() public {
        assembly {
            if a { /* first */ x() }
            if a { x() /* last */ }
            if a { x() } /* after */
            if a { /* before */ x() }
            if a {
                // before
                x()
            }
            if a { /* only */ }
            { /* first */ x() /* last */ }
            switch a // selector
            case 0 { /* before */ x() }
            case 1 {
                // before
                x()
            }
            default { /* before */ x() }
            switch a
            case 0 { x() }
            // own line
            default {
                // before
                x()
            }
            function f() -> r { /* first */ r := 1 /* last */ }

            for {} // init
            lt(i, n) { i := add(i, 1) } {}
            for { let i := 0 } // init
            lt(i, n) // condition
            { i := add(i, 1) } // step
            { x() } // body
            for { let i := 0 } lt(i, n) { i := add(i, 1) } // step
            {
                x()
                y()
            }
            for {} /* init */ a /* condition */ { x() } /* step */ { y() }
            for { let i := 0 }
            // init
            lt(i, n)
            // condition
            { i := add(i, 1) }
            // step
            { x() }
        }
    }

    function last() public {
        assembly {
            function f() { x() } // function
        }
        assembly {
            function f() {
                x()
                y()
            } // function
        }
        assembly {
            for {} a {} {} // loop
        }
        assembly {
            for {
                let i := 0
                let j := 1
            } a {
                x()
                y()
            } {
                x()
                y()
            } // loop
        }
        assembly {
            {
                for {} a {} {
                    x()
                    y()
                }
            } // block
        }
    }
}
