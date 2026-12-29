// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/// An ERC-1271 account that accepts ECDSA signatures of its owner over the exact hash it is given.
/// The owner is immutable, so an EOA that delegates to this code with EIP-7702 shares the owner.
contract TestSmartAccount {
    address public immutable owner;

    constructor(address _owner) {
        owner = _owner;
    }

    receive() external payable {}

    function isValidSignature(bytes32 hash, bytes calldata signature) external view returns (bytes4) {
        require(signature.length == 65, "invalid signature length");
        bytes32 r = bytes32(signature[0:32]);
        bytes32 s = bytes32(signature[32:64]);
        uint8 v = uint8(signature[64]);
        address signer = ecrecover(hash, v, r, s);
        return signer != address(0) && signer == owner ? bytes4(0x1626ba7e) : bytes4(0xffffffff);
    }
}

/// Deploys `TestSmartAccount`s with CREATE2, so their addresses are known before deployment.
contract TestSmartAccountFactory {
    function deploy(address owner, bytes32 salt) external returns (address) {
        return address(new TestSmartAccount{salt: salt}(owner));
    }

    function predict(address owner, bytes32 salt) external view returns (address) {
        bytes32 codeHash =
            keccak256(abi.encodePacked(type(TestSmartAccount).creationCode, abi.encode(owner)));
        return address(uint160(uint256(keccak256(abi.encodePacked(bytes1(0xff), address(this), salt, codeHash)))));
    }
}

/// Answers every call with the ERC-1271 magic value followed by nonzero bytes, which is not an
/// ABI-encoded `bytes4`.
contract TestDirtyAccount {
    fallback() external {
        assembly {
            mstore(0, 0x1626ba7e00000000000000000000000000000000000000000000000000000001)
            return(0, 32)
        }
    }
}
