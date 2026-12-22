// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract TestNFT {
    mapping(uint256 => address) public ownerOf;
    mapping(address => uint256) public balanceOf;
    mapping(uint256 => address) public getApproved;
    mapping(address => mapping(address => bool)) public isApprovedForAll;

    /// Which safeTransferFrom overload ran last: 3 or 4 arguments.
    uint256 public lastSafeTransferArgs;

    constructor() {
        ownerOf[1] = msg.sender;
        balanceOf[msg.sender] = 1;
    }

    function tokenURI(uint256 tokenId) external pure returns (string memory) {
        return tokenId == 1 ? "ipfs://token/1" : "";
    }

    function approve(address to, uint256 tokenId) external {
        require(msg.sender == ownerOf[tokenId], "not owner");
        getApproved[tokenId] = to;
    }

    function setApprovalForAll(address operator, bool approved) external {
        isApprovedForAll[msg.sender][operator] = approved;
    }

    function transferFrom(address from, address to, uint256 tokenId) public {
        require(from == ownerOf[tokenId], "wrong from");
        require(
            msg.sender == from || msg.sender == getApproved[tokenId] || isApprovedForAll[from][msg.sender],
            "not authorized"
        );
        delete getApproved[tokenId];
        balanceOf[from] -= 1;
        balanceOf[to] += 1;
        ownerOf[tokenId] = to;
    }

    function safeTransferFrom(address from, address to, uint256 tokenId) external {
        transferFrom(from, to, tokenId);
        lastSafeTransferArgs = 3;
    }

    function safeTransferFrom(address from, address to, uint256 tokenId, bytes calldata) external {
        transferFrom(from, to, tokenId);
        lastSafeTransferArgs = 4;
    }
}
