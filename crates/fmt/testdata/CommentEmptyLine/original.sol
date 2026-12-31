pragma solidity ^0.8.0;

contract ProofOfConcept {
    // some comment

}

struct BlankLineAfterBrace {

    uint256 a;


    uint256 b;
}

struct CommentAfterBlankLine {

    // comment
    uint256 a;
}

contract BlankLineAfterYulBlock {
    function test() public {
        assembly {
            for {} 1 {} {
                x()
            } // trailing

            // comment
            y()


            if z { x() } // trailing


            y()
        }
    }
}
