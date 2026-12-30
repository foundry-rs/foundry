//! Contains various tests for `forge test` with precompiles.

use alloy_chains::NamedChain;
use alloy_primitives::{B256, U256, hex};
use anvil::{NodeConfig, spawn};
use foundry_common::tempo::pq::{PqKeyType, PqSigningKey};
use foundry_evm_networks::NetworkConfigs;
use foundry_test_utils::{
    rpc::{self, next_rpc_endpoint},
    str,
    util::OutputExt,
};
use serde_json::json;
use std::sync::atomic::Ordering;

#[forgetest_init]
fn precompile_trace_decoding(prj: _, cmd: _) {
    prj.add_test(
        "PrecompileTrace.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract PrecompileCaller {
    constructor() {
        // 0x01 - ECRECOVER
        {
            bytes32 hash = keccak256("test message");
            uint8 v = 27;
            bytes32 r = bytes32(uint256(1));
            bytes32 s = bytes32(uint256(2));
            address(0x01).staticcall(abi.encode(hash, v, r, s));
        }

        // 0x02 - SHA256
        address(0x02).staticcall(abi.encodePacked("hello"));

        // 0x03 - RIPEMD160
        address(0x03).staticcall(abi.encodePacked("hello"));

        // 0x04 - IDENTITY (datacopy)
        address(0x04).staticcall(abi.encodePacked("hello"));

        // 0x05 - MODEXP: compute 2^3 mod 5 = 3
        {
            bytes memory modexpInput = abi.encodePacked(
                uint256(1),  // base length
                uint256(1),  // exponent length
                uint256(1),  // modulus length
                uint8(2),    // base = 2
                uint8(3),    // exponent = 3
                uint8(5)     // modulus = 5
            );
            address(0x05).staticcall(modexpInput);
        }

        // 0x06 - BN254 ADD (ecadd): P + O = P
        {
            uint256 g1x = 1;
            uint256 g1y = 2;
            uint256 zerox = 0;
            uint256 zeroy = 0;
            address(0x06).staticcall(abi.encode(g1x, g1y, zerox, zeroy));
        }

        // 0x07 - BN254 MUL (ecmul): 1 * G = G
        {
            uint256 g1x = 1;
            uint256 g1y = 2;
            uint256 scalar = 1;
            address(0x07).staticcall(abi.encode(g1x, g1y, scalar));
        }

        // 0x08 - BN254 PAIRING: empty input returns success (1)
        address(0x08).staticcall("");

        // 0x09 - BLAKE2F
        {
            bytes memory blake2fInput = new bytes(213);
            blake2fInput[3] = 0x0c; // 12 rounds
            bytes8[8] memory iv = [
                bytes8(0x6a09e667f3bcc908),
                bytes8(0xbb67ae8584caa73b),
                bytes8(0x3c6ef372fe94f82b),
                bytes8(0xa54ff53a5f1d36f1),
                bytes8(0x510e527fade682d1),
                bytes8(0x9b05688c2b3e6c1f),
                bytes8(0x1f83d9abfb41bd6b),
                bytes8(0x5be0cd19137e2179)
            ];
            for (uint256 i = 0; i < 8; i++) {
                for (uint256 j = 0; j < 8; j++) {
                    blake2fInput[4 + i * 8 + j] = iv[i][j];
                }
            }
            blake2fInput[212] = 0x01;
            address(0x09).staticcall(blake2fInput);
        }

        // 0x0B - BLS12-381 G1 ADD (two points at infinity)
        address(0x0B).staticcall(new bytes(256));

        // 0x0C - BLS12-381 G1 MSM
        address(0x0C).staticcall(new bytes(160));

        // 0x0D - BLS12-381 G2 ADD (two points at infinity)
        address(0x0D).staticcall(new bytes(512));

        // 0x0E - BLS12-381 G2 MSM
        address(0x0E).staticcall(new bytes(288));

        // 0x0F - BLS12-381 PAIRING (G1 + G2 infinity points)
        address(0x0F).staticcall(new bytes(384));

        // 0x10 - BLS12-381 MAP FP TO G1
        address(0x10).staticcall(new bytes(64));

        // 0x11 - BLS12-381 MAP FP2 TO G2
        address(0x11).staticcall(new bytes(128));

        // 0x100 - P256VERIFY (secp256r1)
        address(0x100).staticcall(new bytes(160));
    }
}

contract OrdinaryCode {
    function ordinaryCode() external pure returns (bool) {
        return true;
    }
}

contract PrecompileTraceTest is Test {
    function test_precompile_traces() public {
        new PrecompileCaller();
    }

    function test_inactive_p256_address() public {
        OrdinaryCode implementation = new OrdinaryCode();
        vm.etch(address(0x100), address(implementation).code);
        assertTrue(OrdinaryCode(address(0x100)).ordinaryCode());
    }

    function test_mocked_p256_address() public {
        OrdinaryCode implementation = new OrdinaryCode();
        vm.mockFunction(
            address(0x100),
            address(implementation),
            abi.encodeCall(OrdinaryCode.ordinaryCode, ())
        );
        assertTrue(OrdinaryCode(address(0x100)).ordinaryCode());
    }

    function test_p256_redirected_to_other_precompile() public {
        bytes memory callData = abi.encodeCall(OrdinaryCode.ordinaryCode, ());
        vm.mockFunction(address(0x100), address(0x02), callData);
        (bool success, bytes memory result) = address(0x100).call(callData);
        assertTrue(success);
        assertEq(result, abi.encodePacked(sha256(callData)));
    }

    function test_mocked_p256_call() public {
        bytes memory callData = abi.encodeCall(OrdinaryCode.ordinaryCode, ());
        vm.mockCall(address(0x100), callData, abi.encode(true));
        (bool success, bytes memory result) = address(0x100).call(callData);
        assertTrue(success);
        assertTrue(abi.decode(result, (bool)));
    }

    function test_isolated_p256_call() public {
        (bool success,) = address(0x100).call(new bytes(160));
        assertTrue(success);
    }

    function test_isolated_inactive_p256_address() public {
        OrdinaryCode implementation = new OrdinaryCode();
        vm.etch(address(0x100), address(implementation).code);
        (bool success, bytes memory result) =
            address(0x100).call(abi.encodeCall(OrdinaryCode.ordinaryCode, ()));
        assertTrue(success);
        assertTrue(abi.decode(result, (bool)));
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "test_precompile_traces", "-vvvv", "--evm-version", "osaka"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/PrecompileTrace.t.sol:PrecompileTraceTest
[PASS] test_precompile_traces() ([GAS])
Traces:
  [..] PrecompileTraceTest::test_precompile_traces()
    ├─ [..] → new PrecompileCaller@[..]
    │   ├─ [..] PRECOMPILES::ecrecover(0xea83cdcdd06bf61e414054115a551e23133711d0507dcbc07a4bab7dc4581935, 27, 1, 2) [staticcall]
    │   │   └─ ← [Return] 0xBe038042508C42Df7b2A529cd4Cc0a9447c7D2b6
    │   ├─ [..] PRECOMPILES::sha256(0x68656c6c6f) [staticcall]
    │   │   └─ ← [Return] 0x2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
    │   ├─ [..] PRECOMPILES::ripemd(0x68656c6c6f) [staticcall]
    │   │   └─ ← [Return] 0x000000000000000000000000108f07b838241261
    │   ├─ [..] PRECOMPILES::identity(0x68656c6c6f) [staticcall]
    │   │   └─ ← [Return] 0x68656c6c6f
    │   ├─ [..] PRECOMPILES::modexp(1, 1, 1, 0x02, 0x03, 0x05) [staticcall]
    │   │   └─ ← [Return] 0x03
    │   ├─ [..] PRECOMPILES::ecadd(1, 2, 0, 0) [staticcall]
    │   │   └─ ← [Return] (1, 2)
    │   ├─ [..] PRECOMPILES::ecmul(1, 2, 1) [staticcall]
    │   │   └─ ← [Return] (1, 2)
    │   ├─ [..] PRECOMPILES::ecpairing() [staticcall]
    │   │   └─ ← [Return] true
    │   ├─ [..] PRECOMPILES::blake2f(12, [633244976228469098, 4298627039875721147, 3168446158426304060, 17381112106731261861, 15096882533739138641, 2264253069420660123, 7763433881832358687, 8728396173323133019], [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], [0, 0], 1) [staticcall]
    │   │   └─ ← [Return] 0x1a48bfec594a1b13bb024be345656b8af895d662ccbc3f39fb5ecf2ef05942b5acace594cb81cdff6044b5bfaabfea105168676ce5753f6bb559ce3f92ad4850
    │   ├─ [..] PRECOMPILES::bls12G1Add(0x0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   │   └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
    │   ├─ [..] PRECOMPILES::bls12G1Msm(0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   │   └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
    │   ├─ [..] PRECOMPILES::bls12G2Add(0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000, 0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   │   └─ ← [Return] 0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
    │   ├─ [..] PRECOMPILES::bls12G2Msm(0x000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   │   └─ ← [Return] 0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
    │   ├─ [..] PRECOMPILES::bls12PairingCheck(0x000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   │   └─ ← [Return] true
    │   ├─ [..] PRECOMPILES::bls12MapFpToG1(0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   │   └─ ← [Return] 0x0000000000000000000000000000000011a9a0372b8f332d5c30de9ad14e50372a73fa4c45d5f2fa5097f2d6fb93bcac592f2e1711ac43db0519870c7d0ea41500000000000000000000000000000000092c0f994164a0719f51c24ba3788de240ff926b55f58c445116e8bc6a47cd63392fd4e8e22bdf9feaa96ee773222133
    │   ├─ [..] PRECOMPILES::bls12MapFp2ToG2(0x0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [staticcall]
    │   │   └─ ← [Return] 0x00000000000000000000000000000000018320896ec9eef9d5e619848dc29ce266f413d02dd31d9b9d44ec0c79cd61f18b075ddba6d7bd20b7ff27a4b324bfce000000000000000000000000000000000a67d12118b5a35bb02d2e86b3ebfa7e23410db93de39fb06d7025fa95e96ffa428a7a27c3ae4dd4b40bd251ac658892000000000000000000000000000000000260e03644d1a2c321256b3246bad2b895cad13890cbe6f85df55106a0d334604fb143c7a042d878006271865bc359410000000000000000000000000000000004c69777a43f0bda07679d5805e63f18cf4e0e7c6112ac7f70266d199b4f76ae27c6269a3ceebdae30806e9a76aadf5c
    │   ├─ [..] PRECOMPILES::p256Verify(0x0000000000000000000000000000000000000000000000000000000000000000, 0, 0, 0, 0) [staticcall]
    │   │   └─ ← [Return] 0x
    │   └─ ← [Return] 62 bytes of code
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    cmd.forge_fuse()
        .args(["test", "--mt", "test_inactive_p256_address", "-vvvv", "--evm-version", "prague"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Traces:
  [..] PrecompileTraceTest::test_inactive_p256_address()
    ├─ [..] → new OrdinaryCode@[..]
    │   └─ ← [Return] 177 bytes of code
    ├─ [0] VM::etch(0x0000000000000000000000000000000000000100, 0x[..])
    │   └─ ← [Return]
    ├─ [..] 0x0000000000000000000000000000000000000100::ordinaryCode() [staticcall]
    │   └─ ← [Return] true
    └─ ← [Stop]

...
"#]]);

    cmd.forge_fuse()
        .args(["test", "--mt", "test_mocked_p256_address", "-vvvv", "--evm-version", "osaka"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Traces:
  [..] PrecompileTraceTest::test_mocked_p256_address()
    ├─ [..] → new OrdinaryCode@[..]
    │   └─ ← [Return] 177 bytes of code
    ├─ [0] VM::mockFunction(0x0000000000000000000000000000000000000100, OrdinaryCode: [0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f], 0xf4eb3bbd)
    │   └─ ← [Return]
    ├─ [..] 0x0000000000000000000000000000000000000100::ordinaryCode() [staticcall]
    │   └─ ← [Return] true
    └─ ← [Stop]

...
"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--mt",
            "test_p256_redirected_to_other_precompile",
            "-vvvv",
            "--evm-version",
            "osaka",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
...
    ├─ [..] 0x0000000000000000000000000000000000000100::ordinaryCode()
    │   └─ ← [Return] true
...
"#]]);

    cmd.forge_fuse()
        .args(["test", "--mt", "test_mocked_p256_call", "-vvvv", "--evm-version", "osaka"])
        .assert_success()
        .stdout_eq(str![[r#"
...
    ├─ [..] 0x0000000000000000000000000000000000000100::ordinaryCode()
    │   └─ ← [Return] true
...
"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--mt",
            "test_isolated_p256_call",
            "-vvvv",
            "--evm-version",
            "osaka",
            "--isolate",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
...
Traces:
  [..] PrecompileTraceTest::test_isolated_p256_call()
    ├─ [..] PRECOMPILES::p256Verify(0x0000000000000000000000000000000000000000000000000000000000000000, 0, 0, 0, 0)
    │   └─ ← [Return] 0x
    └─ ← [Stop]

...
"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--mt",
            "test_isolated_inactive_p256_address",
            "-vvvv",
            "--evm-version",
            "prague",
            "--isolate",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
...
    ├─ [..] 0x0000000000000000000000000000000000000100::ordinaryCode()
    │   └─ ← [Return] true
...
"#]]);
}

#[forgetest_init]
fn precompile_cheatcode_load_is_read_only(prj: _, cmd: _) {
    prj.add_test(
        "PrecompileCheatcodeLoad.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract PrecompileCheatcodeLoadTest is Test {
    address constant ECRECOVER = address(0x01);
    bytes32 constant SLOT = bytes32(uint256(1));

    function test_load_allows_precompile_target() public view {
        assertEq(vm.load(ECRECOVER, SLOT), bytes32(0));
    }

    function test_mutation_cheatcodes_reject_precompile_target() public {
        (bool storeSuccess,) = address(this).call(abi.encodeCall(this.storePrecompileSlot, ()));
        assertFalse(storeSuccess);

        (bool etchSuccess,) = address(this).call(abi.encodeCall(this.etchPrecompile, ()));
        assertFalse(etchSuccess);
    }

    function storePrecompileSlot() external {
        vm.store(ECRECOVER, SLOT, bytes32(uint256(1)));
    }

    function etchPrecompile() external {
        vm.etch(ECRECOVER, hex"00");
    }
}
   "#,
    );

    cmd.args(["test", "--match-contract", "PrecompileCheatcodeLoadTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/PrecompileCheatcodeLoad.t.sol:PrecompileCheatcodeLoadTest
[PASS] test_load_allows_precompile_target() ([GAS])
[PASS] test_mutation_cheatcodes_reject_precompile_target() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn tempo_t5_hardfork_precompile_smoke(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = NetworkConfigs::with_tempo();
        config.hardfork = Some("tempo:T5".parse::<foundry_config::FoundryHardfork>().unwrap());
    });

    prj.add_test(
        "TempoT5PrecompileSmoke.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface IAddressRegistry {
    function isImplicitlyApproved(address precompile) external view returns (bool);
}

interface ITIP20ChannelReserve {
    function domainSeparator() external view returns (bytes32);
}

contract TempoT5PrecompileSmokeTest is Test {
    address constant ADDRESS_REGISTRY = address(bytes20(hex"FDC0000000000000000000000000000000000000"));
    address constant FEE_MANAGER = address(bytes20(hex"feec000000000000000000000000000000000000"));
    address constant STABLECOIN_DEX = address(bytes20(hex"dec0000000000000000000000000000000000000"));
    address constant TIP20_CHANNEL_RESERVE = address(bytes20(hex"4D50500000000000000000000000000000000000"));

    function test_t5_hardfork_precompile_smoke() public {
        assertGt(TIP20_CHANNEL_RESERVE.code.length, 0);

        IAddressRegistry registry = IAddressRegistry(ADDRESS_REGISTRY);
        assertTrue(registry.isImplicitlyApproved(FEE_MANAGER));
        assertTrue(registry.isImplicitlyApproved(STABLECOIN_DEX));
        assertTrue(registry.isImplicitlyApproved(TIP20_CHANNEL_RESERVE));

        bytes32 separator = ITIP20ChannelReserve(TIP20_CHANNEL_RESERVE).domainSeparator();
        assertTrue(separator != bytes32(0));
    }
}
   "#,
    );

    let stdout = cmd
        .args(["test", "--mt", "test_t5_hardfork_precompile_smoke", "-vvvv"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("AddressRegistry::isImplicitlyApproved"), "{stdout}");
    assert!(stdout.contains("TIP20ChannelReserve::domainSeparator"), "{stdout}");
}

// <https://linear.app/tempoxyz/issue/OSS-1860>
#[forgetest_init]
fn tempo_etch_rejects_native_precompiles(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = NetworkConfigs::with_tempo();
    });

    prj.add_test(
        "TempoEtch.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract TempoEtchTest is Test {
    address constant PATH_USD = address(bytes20(hex"20C0000000000000000000000000000000000000"));
    address constant FEE_MANAGER = address(bytes20(hex"feec000000000000000000000000000000000000"));

    function test_etch_tip20() public {
        vm.etch(PATH_USD, hex"60006000fd");
    }

    function test_etch_system_precompile() public {
        vm.etch(FEE_MANAGER, hex"60006000fd");
    }

    function test_etch_ethereum_precompile() public {
        vm.etch(address(1), hex"60006000fd");
    }

    function test_etch_contract() public {
        address target = makeAddr("target");
        vm.etch(target, hex"60006000fd");
        (bool success,) = target.call("");
        assertFalse(success);
    }

    // The reserve is a precompile only from T5 on, so etched code runs in T4 frames.
    function test_etch_after_downgrade() public {
        address reserve = address(bytes20(hex"4D50500000000000000000000000000000000000"));
        vm.setEvmVersion("tempo:T4");
        vm.etch(reserve, hex"60006000fd");
        (bool success,) = reserve.call("");
        assertFalse(success);
    }

    function test_store() public {
        vm.store(PATH_USD, bytes32(uint256(1234)), bytes32(uint256(1)));
        vm.store(FEE_MANAGER, bytes32(uint256(1234)), bytes32(uint256(2)));
        assertEq(vm.load(PATH_USD, bytes32(uint256(1234))), bytes32(uint256(1)));
        assertEq(vm.load(FEE_MANAGER, bytes32(uint256(1234))), bytes32(uint256(2)));
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "TempoEtchTest"]).assert_failure().stdout_eq(str![[r#"
...
[PASS] test_etch_after_downgrade() ([GAS])
[PASS] test_etch_contract() ([GAS])
...
[PASS] test_store() ([GAS])
...
Failing tests:
Encountered 3 failing tests in test/TempoEtch.t.sol:TempoEtchTest
[FAIL: vm.etch: cannot use precompile 0x0000000000000000000000000000000000000001 as an argument] test_etch_ethereum_precompile() ([GAS])
[FAIL: vm.etch: cannot etch precompile 0xfeEC000000000000000000000000000000000000: calls to it run native code and ignore etched code; use `vm.mockCall` or `vm.mockCallRevert` to change results] test_etch_system_precompile() ([GAS])
[FAIL: vm.etch: cannot etch precompile 0x20C0000000000000000000000000000000000000: calls to it run native code and ignore etched code; use `vm.mockCall` or `vm.mockCallRevert` to change results] test_etch_tip20() ([GAS])

Encountered a total of 3 failing tests, 3 tests succeeded
...
"#]]);
}

#[forgetest_init]
fn tempo_t6_keychain_helpers_and_decoding(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = NetworkConfigs::with_tempo();
        config.hardfork = Some("tempo:T6".parse::<foundry_config::FoundryHardfork>().unwrap());
    });

    prj.add_test(
        "TempoT6KeychainHelpers.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface IAccountKeychain {
    function isAdminKey(address account, address keyId) external view returns (bool);
}

interface ISignatureVerifier {
    function verifyKeychain(address account, bytes32 hash, bytes calldata signature) external view returns (bool);
    function verifyKeychainAdmin(address account, bytes32 hash, bytes calldata signature) external view returns (bool);
}

interface ITIP403Registry {
    function validateReceivePolicy(
        address token,
        address sender,
        address receiver
    ) external view returns (bool authorized, uint8 blockedReason);
}

interface IReceivePolicyGuard {
    function balanceOf(bytes calldata receipt) external view returns (uint256 amount);
}

interface TempoVm {
    function signKeychain(uint256 privateKey, address account, bytes32 digest)
        external
        pure
        returns (bytes memory signature);
    function signKeychainAdmin(uint256 privateKey, address account, bytes32 digest)
        external
        pure
        returns (bytes memory signature);
    function expectKeychainVerified(address account, bytes32 digest, bytes calldata signature) external;
    function expectKeychainAdminVerified(address account, bytes32 digest, bytes calldata signature) external;
}

contract TempoT6KeychainHelpersTest is Test {
    TempoVm constant tempoVm = TempoVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));

    address constant ACCOUNT_KEYCHAIN = address(bytes20(hex"aaaaaaaa00000000000000000000000000000000"));
    address constant SIGNATURE_VERIFIER = address(bytes20(hex"5165300000000000000000000000000000000000"));
    address constant TIP403_REGISTRY = address(bytes20(hex"403c000000000000000000000000000000000000"));
    address constant RECEIVE_POLICY_GUARD = address(bytes20(hex"b10c000000000000000000000000000000000000"));
    address constant PATH_USD = address(bytes20(hex"20c0000000000000000000000000000000000000"));

    uint256 constant ROOT_PK = 0xA11CE;
    uint256 constant ACCESS_PK = 0xB0B;

    IAccountKeychain constant keychain = IAccountKeychain(ACCOUNT_KEYCHAIN);
    ISignatureVerifier constant verifier = ISignatureVerifier(SIGNATURE_VERIFIER);
    ITIP403Registry constant registry = ITIP403Registry(TIP403_REGISTRY);
    IReceivePolicyGuard constant guard = IReceivePolicyGuard(RECEIVE_POLICY_GUARD);

    address root;
    address accessKey;
    bytes32 digest;

    function setUp() public {
        root = vm.addr(ROOT_PK);
        accessKey = vm.addr(ACCESS_PK);
        digest = keccak256("tempo t6 forge keychain");
    }

    function test_sign_keychain_signature_shape_and_missing_key_fails() public {
        bytes memory signature = tempoVm.signKeychain(ACCESS_PK, root, digest);

        assertEq(signature.length, 86);
        assertEq(uint8(signature[0]), 4);
        assertEq(_embeddedAccount(signature), root);
        assertFalse(verifier.verifyKeychain(root, digest, signature));
        assertFalse(verifier.verifyKeychain(address(0xbeef), digest, signature));
    }

    function test_keychain_admin_signature_verifies_root_key_and_rejects_non_admin() public {
        bytes32 adminDigest = _adminDigest("admin");
        bytes memory rootSignature = tempoVm.signKeychainAdmin(ROOT_PK, root, adminDigest);
        bytes memory nonAdminSignature = tempoVm.signKeychainAdmin(ACCESS_PK, root, adminDigest);

        assertTrue(keychain.isAdminKey(root, root));
        assertFalse(keychain.isAdminKey(root, accessKey));
        assertTrue(verifier.verifyKeychainAdmin(root, adminDigest, rootSignature));
        assertFalse(verifier.verifyKeychainAdmin(root, adminDigest, nonAdminSignature));
        assertFalse(verifier.verifyKeychainAdmin(address(0xbeef), adminDigest, rootSignature));
    }

    function test_expect_helpers_match_signature_verifier_calls() public {
        bytes memory signature = tempoVm.signKeychain(ACCESS_PK, root, digest);
        tempoVm.expectKeychainVerified(root, digest, signature);
        verifier.verifyKeychain(root, digest, signature);

        bytes32 adminDigest = _adminDigest("expect-admin");
        bytes memory rootSignature = tempoVm.signKeychainAdmin(ROOT_PK, root, adminDigest);
        tempoVm.expectKeychainAdminVerified(root, adminDigest, rootSignature);
        verifier.verifyKeychainAdmin(root, adminDigest, rootSignature);
    }

    function test_malformed_keychain_signature_reverts() public {
        vm.expectRevert();
        verifier.verifyKeychain(root, digest, hex"04");
    }

    function test_receive_policy_interfaces_are_callable() public {
        (bool authorized, uint8 blockedReason) = registry.validateReceivePolicy(PATH_USD, root, address(0xbeef));
        assertTrue(authorized);
        assertEq(blockedReason, 0);

        bytes memory receipt = abi.encode(
            uint8(1),
            PATH_USD,
            address(0),
            root,
            address(0xbeef),
            uint64(block.timestamp),
            uint64(1),
            uint8(1),
            uint8(0),
            bytes32("forge")
        );
        assertEq(guard.balanceOf(receipt), 0);
    }

    function _adminDigest(string memory label) internal view returns (bytes32) {
        return keccak256(abi.encode(block.chainid, address(this), root, label));
    }

    function _embeddedAccount(bytes memory signature) internal pure returns (address account) {
        assembly {
            account := shr(96, mload(add(signature, 0x21)))
        }
    }
}
   "#,
    );

    let stdout = cmd
        .args(["test", "--mc", "TempoT6KeychainHelpersTest", "-vvvv"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("AccountKeychain::isAdminKey"), "{stdout}");
    assert!(stdout.contains("SignatureVerifier::verifyKeychain"), "{stdout}");
    assert!(stdout.contains("SignatureVerifier::verifyKeychainAdmin"), "{stdout}");
    assert!(stdout.contains("TIP403Registry::validateReceivePolicy"), "{stdout}");
    assert!(stdout.contains("ReceivePolicyGuard::balanceOf"), "{stdout}");
}

#[forgetest_init]
fn tempo_t8_current_committee_decoding(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = NetworkConfigs::with_tempo();
        config.hardfork = Some("tempo:T8".parse::<foundry_config::FoundryHardfork>().unwrap());
    });

    prj.add_test(
        "TempoT8CurrentCommittee.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface ICurrentCommittee {
    error Unauthorized();

    function getCommitteeMembers()
        external
        view
        returns (uint64 epoch, bytes32[] memory publicKeys);

    function setCommitteeMembers(uint64 epoch, bytes32[] calldata publicKeys) external;
}

contract TempoT8CurrentCommitteeTest is Test {
    ICurrentCommittee constant committee =
        ICurrentCommittee(0xC077e00000000000000000000000000000000000);

    function test_get_current_committee() public view {
        (uint64 epoch, bytes32[] memory publicKeys) = committee.getCommitteeMembers();
        assertEq(epoch, 0);
        assertEq(publicKeys.length, 0);
    }

    function test_set_current_committee_is_system_only() public {
        bytes32[] memory publicKeys = new bytes32[](1);
        publicKeys[0] = bytes32(uint256(0x11));

        vm.expectRevert(ICurrentCommittee.Unauthorized.selector);
        committee.setCommitteeMembers(1, publicKeys);
    }
}
   "#,
    );

    let stdout = cmd
        .args(["test", "--mc", "TempoT8CurrentCommitteeTest", "-vvvv"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("CurrentCommittee::getCommitteeMembers"), "{stdout}");
    assert!(stdout.contains("← [Return] 0, []"), "{stdout}");
    assert!(stdout.contains("CurrentCommittee::setCommitteeMembers(1"), "{stdout}");
    assert!(stdout.contains("← [Revert] Unauthorized()"), "{stdout}");
}

// Signatures made by the configurable account cheatcodes verify in the T14 precompiles.
#[forgetest_init]
fn tempo_t14_configurable_account_signatures_verify(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = NetworkConfigs::with_tempo();
        config.hardfork = Some("tempo:T14".parse::<foundry_config::FoundryHardfork>().unwrap());
    });

    prj.add_test(
        "TempoT14ConfigurableAccount.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface TempoVm {
    struct ConfigurableAccountOwner { address owner; uint8 weight; }
    struct ConfigurableAccountConfig { bytes32 salt; uint64 version; uint8 threshold; ConfigurableAccountOwner[] owners; }
    enum OwnerKeyType { Secp256k1, P256, WebAuthn }
    struct OwnerKey { OwnerKeyType keyType; uint256 privateKey; }

    function deriveConfigurableAccount(ConfigurableAccountConfig calldata config) external pure returns (address account);
    function signConfigurableAccount(uint256[] calldata privateKeys, address account, ConfigurableAccountConfig calldata config, bytes32 digest) external pure returns (bytes memory signature);
    function signConfigurableAccount(OwnerKey[] calldata ownerKeys, address account, ConfigurableAccountConfig calldata config, bytes32 digest) external pure returns (bytes memory signature);
    function signKeychainConfigurableAccount(OwnerKey[] calldata ownerKeys, address configurableAccount, ConfigurableAccountConfig calldata config, address account, bytes32 digest) external pure returns (bytes memory signature);
}

interface IConfigurableAccount {
    function deriveAccount(bytes32 salt, uint8 threshold, TempoVm.ConfigurableAccountOwner[] calldata owners) external pure returns (address account);
}

interface IAccountKeychain {
    struct TokenLimit { address token; uint256 amount; uint64 period; }
    struct SelectorRule { bytes4 selector; address[] recipients; }
    struct CallScope { address target; SelectorRule[] selectorRules; }
    struct KeyRestrictions { uint64 expiry; bool enforceLimits; TokenLimit[] limits; bool allowAnyCalls; CallScope[] allowedCalls; }

    function authorizeKey(address keyId, uint8 signatureType, KeyRestrictions calldata config) external;
}

interface ISignatureVerifier {
    function verifyConfigurableAccount(address account, bytes32 hash, bytes calldata signature) external view returns (bool);
    function verifyKeychain(address account, bytes32 hash, bytes calldata signature) external view returns (bool);
}

contract TempoT14ConfigurableAccountTest is Test {
    TempoVm constant tempoVm = TempoVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));
    IConfigurableAccount constant precompile = IConfigurableAccount(address(bytes20(hex"aacc000000000000000000000000000000000000")));
    IAccountKeychain constant keychain = IAccountKeychain(address(bytes20(hex"aaaaaaaa00000000000000000000000000000000")));
    ISignatureVerifier constant verifier = ISignatureVerifier(address(bytes20(hex"5165300000000000000000000000000000000000")));

    uint256 constant ALICE_PK = 0xA11CE;
    uint256 constant P256_PK = 0xCA11;
    uint256 constant WEBAUTHN_PK = 0xBEEF;
    uint256 constant ROOT_PK = 0x5007;

    TempoVm.ConfigurableAccountConfig config;
    address account;
    bytes32 digest = keccak256("tempo t14 configurable account");

    function setUp() public {
        // The WebAuthn, P-256 and secp256k1 owners, in ascending address order.
        config.threshold = 2;
        config.owners.push(TempoVm.ConfigurableAccountOwner(p256Owner(WEBAUTHN_PK), 1));
        config.owners.push(TempoVm.ConfigurableAccountOwner(p256Owner(P256_PK), 1));
        config.owners.push(TempoVm.ConfigurableAccountOwner(vm.addr(ALICE_PK), 1));
        account = tempoVm.deriveConfigurableAccount(config);
    }

    function p256Owner(uint256 privateKey) internal pure returns (address) {
        (uint256 x, uint256 y) = vm.publicKeyP256(privateKey);
        return address(uint160(uint256(keccak256(abi.encode(x, y)))));
    }

    function ownerKeys() internal pure returns (TempoVm.OwnerKey[] memory keys) {
        // The P-256 owner's address is above the WebAuthn owner's, so the cheatcode must sort,
        // and it must drop Alice's key, whose third approval the verifier rejects with
        // `ExcessSignatures`.
        keys = new TempoVm.OwnerKey[](3);
        keys[0] = TempoVm.OwnerKey(TempoVm.OwnerKeyType.P256, P256_PK);
        keys[1] = TempoVm.OwnerKey(TempoVm.OwnerKeyType.Secp256k1, ALICE_PK);
        keys[2] = TempoVm.OwnerKey(TempoVm.OwnerKeyType.WebAuthn, WEBAUTHN_PK);
    }

    function test_derived_account_matches_precompile() public view {
        assertEq(precompile.deriveAccount(config.salt, config.threshold, config.owners), account);
    }

    function test_secp256k1_signature_verifies() public view {
        uint256[] memory keys = new uint256[](1);
        keys[0] = ALICE_PK;
        // Alice alone reaches a threshold of one.
        TempoVm.ConfigurableAccountConfig memory oneOfOne = config;
        oneOfOne.threshold = 1;
        address oneOfOneAccount = tempoVm.deriveConfigurableAccount(oneOfOne);
        bytes memory signature = tempoVm.signConfigurableAccount(keys, oneOfOneAccount, oneOfOne, digest);
        assertTrue(verifier.verifyConfigurableAccount(oneOfOneAccount, digest, signature));
    }

    function test_p256_and_webauthn_signature_verifies() public {
        bytes memory signature = tempoVm.signConfigurableAccount(ownerKeys(), account, config, digest);
        assertTrue(verifier.verifyConfigurableAccount(account, digest, signature));

        vm.expectRevert(abi.encodeWithSignature("InvalidSignature()"));
        verifier.verifyConfigurableAccount(account, keccak256("other"), signature);
    }

    function test_keychain_signature_with_configurable_access_key_verifies() public {
        address root = vm.addr(ROOT_PK);
        bytes memory signature = tempoVm.signKeychainConfigurableAccount(ownerKeys(), account, config, root, digest);
        assertFalse(verifier.verifyKeychain(root, digest, signature));

        IAccountKeychain.KeyRestrictions memory restrictions;
        restrictions.expiry = type(uint64).max;
        restrictions.allowAnyCalls = true;
        vm.prank(root, root);
        keychain.authorizeKey(account, 3, restrictions);
        assertTrue(verifier.verifyKeychain(root, digest, signature));
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "TempoT14ConfigurableAccountTest"]).assert_success().stdout_eq(str![
        [r#"
...
Ran 4 tests for test/TempoT14ConfigurableAccount.t.sol:TempoT14ConfigurableAccountTest
[PASS] test_derived_account_matches_precompile() ([GAS])
[PASS] test_keychain_signature_with_configurable_access_key_verifies() ([GAS])
[PASS] test_p256_and_webauthn_signature_verifies() ([GAS])
[PASS] test_secp256k1_signature_verifies() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);

    cmd.forge_fuse()
        .args(["test", "--mt", "test_derived_account_matches_precompile", "-vvvv"])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/TempoT14ConfigurableAccount.t.sol:TempoT14ConfigurableAccountTest
[PASS] test_derived_account_matches_precompile() ([GAS])
Traces:
  [..] TempoT14ConfigurableAccountTest::test_derived_account_matches_precompile()
    ├─ [..] ConfigurableAccount::deriveAccount(0x0000000000000000000000000000000000000000000000000000000000000000, 2, [ConfigurableAccountOwner({ owner: 0x22F8f1c700f14B68f0B4987348685d08A67f8444, weight: 1 }), ConfigurableAccountOwner({ owner: 0x2529d5fD061c1d4E7350Bec775cE38FbB39a434a, weight: 1 }), ConfigurableAccountOwner({ owner: 0xe05fcC23807536bEe418f142D19fa0d21BB0cfF7, weight: 1 })]) [staticcall]
    │   └─ ← [Return] 0xFf9A5F2996A1C7EA2F1739C754589F995BC688D1
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Signatures made by the post-quantum cheatcodes verify in the T15 precompiles, and their private
// keys stay out of traces.
#[forgetest_init]
fn tempo_t15_post_quantum_signatures_verify(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = NetworkConfigs::with_tempo();
        config.hardfork = Some("tempo:T15".parse::<foundry_config::FoundryHardfork>().unwrap());
    });
    let slh_dsa_key = PqSigningKey::random(PqKeyType::SlhDsa128s).private_key();

    prj.add_test(
        "TempoT15PostQuantum.t.sol",
        &r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface TempoVm {
    struct ConfigurableAccountOwner { address owner; uint8 weight; }
    struct ConfigurableAccountConfig { bytes32 salt; uint64 version; uint8 threshold; ConfigurableAccountOwner[] owners; }
    enum OwnerKeyType { Secp256k1, P256, WebAuthn, MlDsa65 }
    struct OwnerKey { OwnerKeyType keyType; uint256 privateKey; }

    function deriveConfigurableAccount(ConfigurableAccountConfig calldata config) external pure returns (address account);
    function configurableAccountDigest(address account, uint64 version, bytes32 digest) external pure returns (bytes32);
    function encodeConfigurableAccountSignature(address account, ConfigurableAccountConfig calldata config, bytes[] calldata ownerSignatures) external pure returns (bytes memory signature);
    function signConfigurableAccount(OwnerKey[] calldata ownerKeys, address account, ConfigurableAccountConfig calldata config, bytes32 digest) external pure returns (bytes memory signature);
    function signMlDsa65(uint256 privateKey, bytes32 digest) external pure returns (bytes memory signature);
    function publicKeyMlDsa65(uint256 privateKey) external pure returns (bytes memory publicKey, address keyAddr);
    function signSlhDsa128s(bytes calldata privateKey, bytes32 digest) external pure returns (bytes memory signature);
    function publicKeySlhDsa128s(bytes calldata privateKey) external pure returns (bytes32 publicKey, address keyAddr);
}

interface ISignatureVerifier {
    function recover(bytes32 hash, bytes calldata signature) external view returns (address signer);
    function verify(address signer, bytes32 hash, bytes calldata signature) external view returns (bool);
    function verifyConfigurableAccount(address account, bytes32 hash, bytes calldata signature) external view returns (bool);
}

contract TempoT15PostQuantumTest is Test {
    TempoVm constant tempoVm = TempoVm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));
    ISignatureVerifier constant verifier = ISignatureVerifier(address(bytes20(hex"5165300000000000000000000000000000000000")));

    uint256 constant ML_DSA_KEY = 0xCA5E;
    bytes constant SLH_DSA_KEY = hex"<slh-dsa-key>";
    bytes32 digest = keccak256("tempo t15 post-quantum");

    function test_ml_dsa_65_signature_verifies() public view {
        (bytes memory publicKey, address signer) = tempoVm.publicKeyMlDsa65(ML_DSA_KEY);
        bytes memory signature = tempoVm.signMlDsa65(ML_DSA_KEY, digest);
        assertEq(publicKey.length, 1952);
        assertEq(signature.length, 1 + 1952 + 3309);
        assertEq(uint8(signature[0]), 0x0a);
        assertEq(verifier.recover(digest, signature), signer);
        assertFalse(verifier.verify(address(this), digest, signature));
    }

    function test_slh_dsa_128s_signature_verifies() public view {
        (bytes32 publicKey, address signer) = tempoVm.publicKeySlhDsa128s(SLH_DSA_KEY);
        bytes memory signature = tempoVm.signSlhDsa128s(SLH_DSA_KEY, digest);
        // The private key ends with the public key.
        assertEq(publicKey, bytes32(vm.parseBytes("0x<slh-dsa-public-key>")));
        assertEq(signature.length, 1 + 32 + 7856);
        assertEq(uint8(signature[0]), 0x06);
        assertEq(verifier.recover(digest, signature), signer);
        assertFalse(verifier.verify(address(this), digest, signature));
    }

    function test_owners_sign_for_configurable_account() public view {
        (, address mlDsaOwner) = tempoVm.publicKeyMlDsa65(ML_DSA_KEY);
        (, address slhDsaOwner) = tempoVm.publicKeySlhDsa128s(SLH_DSA_KEY);
        TempoVm.ConfigurableAccountConfig memory config;
        config.threshold = 1;
        config.owners = new TempoVm.ConfigurableAccountOwner[](2);
        bool mlDsaFirst = mlDsaOwner < slhDsaOwner;
        config.owners[mlDsaFirst ? 0 : 1] = TempoVm.ConfigurableAccountOwner(mlDsaOwner, 1);
        config.owners[mlDsaFirst ? 1 : 0] = TempoVm.ConfigurableAccountOwner(slhDsaOwner, 1);
        address account = tempoVm.deriveConfigurableAccount(config);

        TempoVm.OwnerKey[] memory keys = new TempoVm.OwnerKey[](1);
        keys[0] = TempoVm.OwnerKey(TempoVm.OwnerKeyType.MlDsa65, ML_DSA_KEY);
        bytes memory signature = tempoVm.signConfigurableAccount(keys, account, config, digest);
        assertTrue(verifier.verifyConfigurableAccount(account, digest, signature));

        bytes[] memory approvals = new bytes[](1);
        approvals[0] = tempoVm.signSlhDsa128s(
            SLH_DSA_KEY, tempoVm.configurableAccountDigest(account, 0, digest)
        );
        signature = tempoVm.encodeConfigurableAccountSignature(account, config, approvals);
        assertTrue(verifier.verifyConfigurableAccount(account, digest, signature));
    }
}
   "#
        .replace("<slh-dsa-key>", &hex::encode(&slh_dsa_key))
        .replace("<slh-dsa-public-key>", &hex::encode(&slh_dsa_key[32..])),
    );

    cmd.args(["test", "--mc", "TempoT15PostQuantumTest"]).assert_success().stdout_eq(str![[r#"
...
Ran 3 tests for test/TempoT15PostQuantum.t.sol:TempoT15PostQuantumTest
[PASS] test_ml_dsa_65_signature_verifies() ([GAS])
[PASS] test_owners_sign_for_configurable_account() ([GAS])
[PASS] test_slh_dsa_128s_signature_verifies() ([GAS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    let traces = cmd
        .forge_fuse()
        .args(["test", "--mc", "TempoT15PostQuantumTest", "-vvvvv"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(traces.contains(r#"signSlhDsa128s("<pk>", "#), "{traces}");
    assert!(traces.contains(r#"signMlDsa65("<pk>", "#), "{traces}");
    assert!(!traces.contains(&hex::encode(&slh_dsa_key[..32])), "{traces}");
}

// tests transfer using celo precompile.
// <https://github.com/foundry-rs/foundry/issues/11622>
#[forgetest_init]
fn celo_transfer(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = NetworkConfigs::with_celo();
    });

    prj.add_test(
        "CeloTransfer.t.sol",
        r#"
import "forge-std/Test.sol";

interface IERC20 {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

contract CeloTransferTest is Test {
    IERC20 celo = IERC20(0x471EcE3750Da237f93B8E339c536989b8978a438);
    IERC20 usdc = IERC20(0xcebA9300f2b948710d2653dD7B07f33A8B32118C);
    IERC20 usdt = IERC20(0x48065fbBE25f71C9282ddf5e1cD6D6A887483D5e);

    address binanceAccount = 0xf6436829Cf96EA0f8BC49d300c536FCC4f84C4ED;
    address recipient = makeAddr("recipient");

    function setUp() public {
        // Some nodes behind this endpoint do not know the newest block yet.
        string memory url = "https://forno.celo.org";
        uint256 head = vm.parseUint(vm.toString(vm.rpc(url, "eth_blockNumber", "[]")));
        vm.createSelectFork(url, head - 10);
    }

    function testCeloBalance() external {
        console2.log("recipient balance before", celo.balanceOf(recipient));
        vm.prank(binanceAccount);
        celo.transfer(recipient, 100);
        console2.log("recipient balance after", celo.balanceOf(recipient));
        assertEq(celo.balanceOf(recipient), 100);
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "testCeloBalance", "-vvv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/CeloTransfer.t.sol:CeloTransferTest
[PASS] testCeloBalance() ([GAS])
Logs:
  recipient balance before 0
  recipient balance after 100

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn flaky_arbitrum_fork_arbsys_arb_block_number(prj: _, cmd: _) {
    prj.add_test(
        "ArbitrumArbSys.t.sol",
        &r#"
import "forge-std/Test.sol";

interface ArbSys {
    function arbBlockNumber() external view returns (uint256);
}

contract ArbitrumArbSysTest is Test {
    function test_arbitrum_fork_arbsys_arb_block_number() public {
        vm.createSelectFork("<rpc>", 75219831);

        assertEq(ArbSys(address(0x64)).arbBlockNumber(), 75219831);
        assertLt(block.number, 75219831);

        (bool success,) = address(0x64).staticcall{gas: 2}(
            abi.encodeWithSelector(ArbSys.arbBlockNumber.selector)
        );
        assertFalse(success);

        vm.rollFork(75219832);
        assertEq(ArbSys(address(0x64)).arbBlockNumber(), 75219832);
    }
}
   "#
        .replace("<rpc>", &next_rpc_endpoint(NamedChain::Arbitrum)),
    );

    cmd.args(["test", "--mt", "test_arbitrum_fork_arbsys_arb_block_number"]).assert_success();
}

// Nitro serves ArbSys as a precompile, so calls to it pay the warm account access cost, and
// `arbBlockNumber()` charges 803 gas: 800 to open the ArbOS state and 3 to copy the result.
// Without a fork it reports the current block, following `vm.roll`.
#[forgetest_init]
fn arbitrum_arbsys_arb_block_number_gas(prj: _, cmd: _) {
    prj.add_test(
        "ArbSysGas.t.sol",
        r#"
import "forge-std/Test.sol";

function callArbBlockNumber() view returns (uint256 blockNumber, uint256 gasUsed) {
    assembly {
        mstore(0, shl(224, 0xa3b1b31d))
        let before := gas()
        let success := staticcall(gas(), 0x64, 0, 4, 0, 32)
        gasUsed := sub(before, gas())
        if iszero(success) { revert(0, 0) }
        blockNumber := mload(0)
    }
}

contract ArbSysCaller {
    uint256 calls;

    function arbBlockNumber() external returns (uint256 blockNumber, uint256 gasUsed) {
        calls++;
        return callArbBlockNumber();
    }
}

contract ArbSysConstructor {
    uint256 public blockNumber;
    uint256 public gasUsed;

    constructor() {
        (blockNumber, gasUsed) = callArbBlockNumber();
    }
}

contract ArbSysGasTest is Test {
    function test_arbsys_arb_block_number_gas() public {
        (uint256 blockNumber, uint256 gasUsed) = callArbBlockNumber();
        assertEq(blockNumber, block.number);
        // 100 for the warm access and 803 inside ArbSys, plus the surrounding stack operations. A
        // cold access alone would cost 2600.
        assertGe(gasUsed, 903);
        assertLt(gasUsed, 1000);

        vm.roll(1234);
        (blockNumber,) = callArbBlockNumber();
        assertEq(blockNumber, 1234);
    }

    function test_arbsys_isolated_call_gas() public {
        ArbSysCaller caller = new ArbSysCaller();
        (uint256 blockNumber, uint256 gasUsed) = caller.arbBlockNumber();

        assertEq(blockNumber, block.number);
        assertGe(gasUsed, 903);
        assertLt(gasUsed, 1000);
    }

    function test_arbsys_isolated_create_gas() public {
        ArbSysConstructor created = new ArbSysConstructor();

        assertEq(created.blockNumber(), block.number);
        assertGe(created.gasUsed(), 903);
        assertLt(created.gasUsed(), 1000);
    }

    function test_arbsys_other_selector_uses_code() public {
        vm.etch(address(0x64), hex"602a60005260206000f3");

        (bool success, bytes memory output) = address(0x64).staticcall(hex"deadbeef");
        assertTrue(success);
        assertEq(abi.decode(output, (uint256)), 42);

        (uint256 blockNumber,) = callArbBlockNumber();
        assertEq(blockNumber, block.number);
    }
}
"#,
    );

    cmd.env("FOUNDRY_CHAIN_ID", "42161");
    cmd.args(["test", "--mt", "test_arbsys_", "--isolate"]).assert_success().stdout_eq(str![[r#"
...
Ran 4 tests for test/ArbSysGas.t.sol:ArbSysGasTest
[PASS] test_arbsys_arb_block_number_gas() ([GAS])
[PASS] test_arbsys_isolated_call_gas() ([GAS])
[PASS] test_arbsys_isolated_create_gas() ([GAS])
[PASS] test_arbsys_other_selector_uses_code() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// HyperEVM's read precompiles return HyperCore state, which a fork reads from its endpoint. A call
// pays the warm account access cost and 1000 gas plus 33 per byte of input and output.
#[forgetest_init]
async fn hyperevm_fork_read_precompile(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test().with_chain_id(Some(NamedChain::Hyperliquid as u64))).await;
    let anvil = handle.http_endpoint();
    let (answering, calls) = rpc::spawn_rpc_proxy_canned_method(
        anvil.clone(),
        "eth_call",
        json!(B256::from(U256::from(1234))),
    )
    .await;
    let error = async |code, message| {
        rpc::spawn_rpc_proxy_method_error(anvil.clone(), "eth_call", code, message).await
    };
    let rejecting = error(-32003, "EVM error: PrecompileError").await;
    let unavailable = error(-32003, "state unavailable").await;

    prj.add_test(
        "HyperEvmRead.t.sol",
        &r#"
import "forge-std/Test.sol";

address constant ORACLE_PX = 0x0000000000000000000000000000000000000807;

function oraclePx(uint256 gasLimit) view returns (bool success, uint256 px, uint256 gasUsed) {
    assembly {
        mstore(0, 1)
        let before := gas()
        success := staticcall(gasLimit, ORACLE_PX, 0, 32, 0, 32)
        gasUsed := sub(before, gas())
        px := mload(0)
    }
}

contract HyperEvmReadTest is Test {
    // The precompiles are warm in calls that start on the fork.
    function setUp() public {
        vm.createSelectFork("<answering>");
    }

    function test_read() public {
        (bool success, uint256 px, uint256 gasUsed) = oraclePx(gasleft());
        assertTrue(success);
        assertEq(px, 1234);
        // 100 for the warm access and 3112 inside the precompile, plus the surrounding stack
        // operations. A cold access alone would cost 2600.
        assertGe(gasUsed, 3212);
        assertLt(gasUsed, 3300);

        (success, px,) = oraclePx(3112);
        assertTrue(success);
        assertEq(px, 1234);
        (success,,) = oraclePx(3111);
        assertFalse(success);

        // Code at the address runs instead: `PUSH1 7 PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN`.
        vm.etch(ORACLE_PX, hex"600760005260206000f3");
        (success, px,) = oraclePx(gasleft());
        assertTrue(success);
        assertEq(px, 7);
    }

    function test_mock_leaves_other_inputs_to_the_endpoint() public {
        vm.mockCall(ORACLE_PX, abi.encode(2), abi.encode(42));

        (, bytes memory output) = ORACLE_PX.staticcall(abi.encode(2));
        assertEq(abi.decode(output, (uint256)), 42);
        (, output) = ORACLE_PX.staticcall(abi.encode(3));
        assertEq(abi.decode(output, (uint256)), 1234);
    }

    // An endpoint without a precompile at the address answers without data.
    function test_unused_address_is_an_empty_account() public {
        vm.createSelectFork("<origin>");

        (bool success, uint256 px, uint256 gasUsed) = oraclePx(gasleft());
        assertTrue(success);
        assertEq(px, 1);
        assertLt(gasUsed, 200);
    }

    function test_rejected_input_uses_all_gas() public {
        vm.createSelectFork("<rejecting>");

        (bool success,, uint256 gasUsed) = oraclePx(50000);
        assertFalse(success);
        assertGe(gasUsed, 50000);
    }

    // An endpoint that cannot answer fails the test instead of reverting the call, which the
    // caller could take for a result. `read` is not `view`, so with isolation, the default, it
    // runs as a nested transaction.
    function test_endpoint_error_fails() public {
        vm.createSelectFork("<unavailable>");

        try this.read() {} catch {}
    }

    function read() external {
        oraclePx(gasleft());
    }
}
   "#
        .replace("<answering>", &answering)
        .replace("<origin>", &anvil)
        .replace("<rejecting>", &rejecting)
        .replace("<unavailable>", &unavailable),
    );

    cmd.args(["test", "--nmt", "test_endpoint_error_fails"]).assert_success();
    // Equal calls are read from the endpoint once: the two tests on this fork read one input each.
    assert_eq!(calls.load(Ordering::Relaxed), 2);

    cmd.forge_fuse()
        .args(["test", "--mt", "test_endpoint_error_fails"])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/HyperEvmRead.t.sol:HyperEvmReadTest
[FAIL: EVM error; database error: failed to process AnyRequest: failed to read HyperEVM precompile 0x0000000000000000000000000000000000000807; error code -32003: state unavailable] test_endpoint_error_fails() (block: 0) ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/HyperEvmRead.t.sol:HyperEvmReadTest
[FAIL: EVM error; database error: failed to process AnyRequest: failed to read HyperEVM precompile 0x0000000000000000000000000000000000000807; error code -32003: state unavailable] test_endpoint_error_fails() (block: 0) ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);

    cmd.forge_fuse()
        .args(["test", "--mt", "test_endpoint_error_fails", "--no-isolate"])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/HyperEvmRead.t.sol:HyperEvmReadTest
[FAIL: EVM error; database error: failed to process AnyRequest: failed to read HyperEVM precompile 0x0000000000000000000000000000000000000807; error code -32003: state unavailable] test_endpoint_error_fails() (block: 0) ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/HyperEvmRead.t.sol:HyperEvmReadTest
[FAIL: EVM error; database error: failed to process AnyRequest: failed to read HyperEVM precompile 0x0000000000000000000000000000000000000807; error code -32003: state unavailable] test_endpoint_error_fails() (block: 0) ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// The endpoint is asked again after it rejected a read, so an invariant that reads from it is
// always checked again.
#[forgetest_init]
async fn hyperevm_fork_invariant_repeats_rejected_read(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test().with_chain_id(Some(NamedChain::Hyperliquid as u64))).await;
    let (answering, _) = rpc::spawn_rpc_proxy_canned_method(
        handle.http_endpoint(),
        "eth_call",
        json!(B256::from(U256::from(1234))),
    )
    .await;
    let rejecting_first = rpc::spawn_rpc_proxy_method_error_once(
        answering,
        "eth_call",
        0,
        -32003,
        "EVM error: PrecompileError",
    )
    .await;

    prj.update_config(|config| {
        // Checks are never skipped while `tx.gasprice` is overridden with the fork's.
        config.gas_price = Some(0);
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.shrink_run_limit = 0;
    });
    prj.add_test(
        "HyperEvmInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract HyperEvmInvariantTest is Test {
    bool started;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = this.step.selector;
        targetSelector(FuzzSelector(address(this), selectors));
    }

    function step() external {
        started = true;
    }

    // Reads nothing before the campaign's first call.
    function invariant_rejected() public view {
        if (started) {
            (bool success,) = address(0x807).staticcall{gas: 50000}(abi.encode(1));
            require(!success, "answered");
        }
    }
}
"#,
    );

    cmd.args(["test", "--fuzz-seed", "1", "--fork-url", &rejecting_first])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: answered]
...
 invariant_rejected() (block: 0) (runs: 1, calls: 2, reverts: 0)
...
"#]]);
}

#[forgetest_init]
fn tempo_precompile_storage_accesses(prj: _, cmd: _) {
    prj.update_config(|config| config.networks = NetworkConfigs::with_tempo());
    prj.add_test(
        "TempoPrecompileStorage.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface ITIP20 {
    function balanceOf(address account) external view returns (uint256);
    function totalSupply() external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

contract TempoPrecompileStorageTest is Test {
    ITIP20 constant PATH_USD = ITIP20(address(bytes20(hex"20C0000000000000000000000000000000000000")));
    address constant FEE_MANAGER = address(bytes20(hex"feec000000000000000000000000000000000000"));
    uint256 constant TOTAL_SUPPLY_SLOT = 8;
    uint256 constant BALANCES_SLOT = 9;

    address alice = makeAddr("alice");
    address bob = makeAddr("bob");

    function balanceSlot(address account) internal pure returns (bytes32) {
        return keccak256(abi.encode(account, BALANCES_SLOT));
    }

    function test_accesses_records_precompile_reads() public {
        // Fee handling reads fee manager storage before the test call, while not recording.
        vm.record();
        PATH_USD.balanceOf(alice);
        vm.stopRecord();
        PATH_USD.balanceOf(bob);
        (bytes32[] memory reads, bytes32[] memory writes) = vm.accesses(address(PATH_USD));
        assertEq(reads.length, 1);
        assertEq(reads[0], balanceSlot(alice));
        assertEq(writes.length, 0);
        (bytes32[] memory feeReads,) = vm.accesses(FEE_MANAGER);
        assertEq(feeReads.length, 0);
    }

    function test_accesses_records_precompile_writes() public {
        deal(address(PATH_USD), alice, 10e6);
        vm.record();
        vm.prank(alice);
        PATH_USD.transfer(bob, 1e6);
        (, bytes32[] memory writes) = vm.accesses(address(PATH_USD));
        bool aliceWritten;
        bool bobWritten;
        for (uint256 i; i < writes.length; i++) {
            aliceWritten = aliceWritten || writes[i] == balanceSlot(alice);
            bobWritten = bobWritten || writes[i] == balanceSlot(bob);
        }
        assertTrue(aliceWritten);
        assertTrue(bobWritten);
    }

    function test_deal_tip20() public {
        uint256 supply = PATH_USD.totalSupply();
        deal(address(PATH_USD), alice, 1234e6);
        assertEq(PATH_USD.balanceOf(alice), 1234e6);
        assertEq(PATH_USD.totalSupply(), supply);
        assertEq(vm.load(address(PATH_USD), balanceSlot(alice)), bytes32(uint256(1234e6)));

        deal(address(PATH_USD), bob, 1e6, true);
        assertEq(PATH_USD.totalSupply(), supply + 1e6);
        assertEq(vm.load(address(PATH_USD), bytes32(TOTAL_SUPPLY_SLOT)), bytes32(supply + 1e6));

        vm.prank(alice);
        PATH_USD.transfer(bob, 1e6);
        assertEq(PATH_USD.balanceOf(alice), 1233e6);
        assertEq(PATH_USD.balanceOf(bob), 2e6);
    }

    function test_deal_tip20_after_revert_to_state() public {
        uint256 snapshot = vm.snapshotState();
        deal(address(PATH_USD), alice, 1e6);
        vm.revertToState(snapshot);
        deal(address(PATH_USD), alice, 7e6);
        assertEq(PATH_USD.balanceOf(alice), 7e6);
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "TempoPrecompileStorageTest"]).assert_success().stdout_eq(str![[
        r#"
...
Ran 4 tests for test/TempoPrecompileStorage.t.sol:TempoPrecompileStorageTest
[PASS] test_accesses_records_precompile_reads() ([GAS])
[PASS] test_accesses_records_precompile_writes() ([GAS])
[PASS] test_deal_tip20() ([GAS])
[PASS] test_deal_tip20_after_revert_to_state() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}
