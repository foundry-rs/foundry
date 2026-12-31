// config: bracket_spacing = true
contract Contract {
    function test() {
        unchecked {
            a += 1;
        }

        unchecked {
            a += 1;
        }
        2 + 2;

        unchecked {
            a += 1;
        }
        unchecked { }

        1 + 1;
    }
}

contract CommentsOnly {
    modifier m() {
        // modifier
    }

    constructor() {
        // constructor
    }

    receive() external payable { /* mixed */ }

    function test() external { // trailing
        // isolated
    }

    function statements() external {
        unchecked {
            // isolated
        }
        unchecked { } // trailing
        unchecked { // trailing
            // isolated
        }
        unchecked { /* mixed */ // trailing
            // isolated
        }
        unchecked {
            // before the block
        }
        {
            // isolated

            /* isolated */
        }
        if (c) {
            // if
        } else if (d) {
            // else if
        } else {
            // else
        }
        while (c) {
            // while
        }
        for (;;) { // trailing
            // for
        }
        do {
            // do
        } while (c);
        assembly {
            // assembly
        }
        assembly { // trailing
            // assembly
        }
        assembly {
            {
                // block
            }
            if c {
                // if
            }
            for {
                // init
            } c {
                // step
            } {
                // body
            }
            function f() { // trailing
                // function
            }
            switch c
            case 0 {
                // case
            }
            default {
                // default
            }
        }
    }
}
