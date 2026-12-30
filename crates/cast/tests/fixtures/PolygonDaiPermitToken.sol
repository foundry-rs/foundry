// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

// Polygon PoS DAI permit fixture that ports permit from maticnetwork/pos-portal UChildDAI.sol and
// its salt-based domain from EIP712BaseLegacy.sol. Like the deployed token, it has no
// DOMAIN_SEPARATOR(), nonces(), version(), or eip712Domain().
contract TestToken {
    string public constant name = "(PoS) Dai Stablecoin";
    string public constant ERC712_VERSION = "1";
    // keccak256("Permit(address holder,address spender,uint256 nonce,uint256 expiry,bool allowed)");
    bytes32 public constant PERMIT_TYPEHASH = 0xea2aa0a1be11a07ed86d755c93467f4f82362b452371d1ba94d1715123511acb;
    bytes32 internal domainSeperator;
    mapping(address => uint256) internal nonces;
    mapping(address => mapping(address => uint256)) public allowance;
    event Approval(address indexed owner, address indexed spender, uint256 value);

    constructor() {
        domainSeperator = keccak256(abi.encode(
            keccak256("EIP712Domain(string name,string version,address verifyingContract,bytes32 salt)"),
            keccak256(bytes(name)), keccak256(bytes(ERC712_VERSION)), address(this), bytes32(block.chainid)
        ));
    }

    function getDomainSeperator() public view returns (bytes32) {
        return domainSeperator;
    }

    function getNonce(address user) public view returns (uint256 nonce) {
        nonce = nonces[user];
    }

    function permit(address holder, address spender, uint256 nonce, uint256 expiry,
        bool allowed, uint8 v, bytes32 r, bytes32 s) external {
        bytes32 digest = keccak256(abi.encodePacked("\x19\x01", getDomainSeperator(),
            keccak256(abi.encode(PERMIT_TYPEHASH, holder, spender, nonce, expiry, allowed))));
        require(holder == ecrecover(digest, v, r, s), "UChildDAI: INVALID-PERMIT");
        require(expiry == 0 || block.timestamp <= expiry, "UChildDAI: PERMIT-EXPIRED");
        require(nonce == nonces[holder]++, "UChildDAI: INVALID-NONCE");
        uint256 wad = allowed ? type(uint256).max : 0;
        allowance[holder][spender] = wad;
        emit Approval(holder, spender, wad);
    }
}
