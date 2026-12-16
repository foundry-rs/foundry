//@compile-flags: --only-lint erc20-unchecked-transfer unused-return

// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

interface IToken {
    function transfer(address to, uint256 amount) external returns (bool);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
    function balanceOf(address owner) external view returns (uint256);
    function quote() external view returns (uint256, bool);
    function burn(uint256 amount) external;
}

contract Child {}

contract TryCallReturns {
    function tryCalls(IToken token, address to, uint256 amount) external {
        try token.transfer{gas: 50_000}(to, amount) {} catch {} //~WARN: ERC20 `transfer` or `transferFrom` call does not check the return value
        try token.transferFrom(msg.sender, to, amount) {} catch (bytes memory) {} //~WARN: ERC20 `transfer` or `transferFrom` call does not check the return value
        try token.transfer(to, amount) returns (bool) {} catch {} //~WARN: ERC20 `transfer` or `transferFrom` call does not check the return value
        try token.balanceOf{gas: 50_000}(to) {} catch {} //~WARN: return value of an external call is not used
        try token.quote() returns (uint256 price, bool) { require(price > 0); } catch {} //~WARN: return value of an external call is not used

        try token.transfer(to, amount) returns (bool ok) { require(ok); } catch {}
        try token.balanceOf(to) returns (uint256 balance) { require(balance >= amount); } catch {}
        try token.burn(amount) {} catch {}
        try new Child() {} catch {}
    }
}
