// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract TestMultiToken {
    mapping(address => mapping(uint256 => uint256)) public balanceOf;
    mapping(address => mapping(address => bool)) public isApprovedForAll;

    /// The data argument of the last transfer.
    bytes public lastData;

    constructor() {
        balanceOf[msg.sender][1] = 100;
        balanceOf[msg.sender][2] = 50;
    }

    function uri(uint256 id) external pure returns (string memory) {
        return id == 255 ? "ipfs://token/{id}.json" : "";
    }

    function setApprovalForAll(address operator, bool approved) external {
        isApprovedForAll[msg.sender][operator] = approved;
    }

    function safeTransferFrom(address from, address to, uint256 id, uint256 value, bytes calldata data) public {
        require(msg.sender == from || isApprovedForAll[from][msg.sender], "not authorized");
        balanceOf[from][id] -= value;
        balanceOf[to][id] += value;
        lastData = data;
    }

    function safeBatchTransferFrom(
        address from,
        address to,
        uint256[] calldata ids,
        uint256[] calldata values,
        bytes calldata data
    ) external {
        require(ids.length == values.length, "length mismatch");
        for (uint256 i = 0; i < ids.length; i++) {
            safeTransferFrom(from, to, ids[i], values[i], data);
        }
    }
}
