pragma solidity ^0.8.8;

type Hello is uint256;

type Allowances is mapping(
    address owner => mapping(address spender => uint256 allowance)
);

contract TypeDefinition {
    event Moon(Hello world);

    function demo(Hello world) public {
        world = Hello.wrap(Hello.unwrap(world) + 1337);
        emit Moon(world);
    }
}
