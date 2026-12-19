use super::symbolic_helpers::{assert_symbolic, assert_symbolic_witness};
use foundry_test_utils::{forgetest_init, str};

// ---------------------------------------------------------------------------
// Classic DAO-style reentrancy.
// ---------------------------------------------------------------------------
// Vault that updates state AFTER the external call. An Attacker contract
// reenters `withdraw` from its `receive` function and drains more than its
// deposit. The symbolic engine must follow the cross-contract call stack.
#[forgetest_init]
fn reentrancy_dao_classic(prj: _, cmd: _) {
    prj.add_test(
        "ReentrancyDao.t.sol",
        r#"
import "forge-std/Test.sol";

contract Vault {
    mapping(address => uint256) public balances;

    function deposit() external payable {
        balances[msg.sender] += msg.value;
    }

    function withdraw(uint256 amount) external {
        require(balances[msg.sender] >= amount);
        (bool ok,) = msg.sender.call{value: amount}("");
        require(ok);
        // BUG: state update after external call.
        balances[msg.sender] -= amount;
    }
}

contract Attacker {
    Vault v;
    uint256 public stolen;

    constructor(Vault _v) payable {
        v = _v;
        v.deposit{value: msg.value}();
    }

    function attack() external {
        v.withdraw(1);
    }

    receive() external payable {
        stolen += msg.value;
        if (address(v).balance >= 1) {
            v.withdraw(1);
        }
    }
}

contract ReentrancyDao is Test {
    /// forge-config: default.symbolic.depth = 4096
    function checkVaultCannotBeDrained() public {
        Vault v = new Vault();
        vm.deal(address(this), 3);
        v.deposit{value: 1}();
        Attacker a = new Attacker{value: 1}(v);
        a.attack();
        // The attacker deposited 1 wei; should never recover more.
        assert(a.stolen() <= 1);
    }
}
"#,
    );

    // No symbolic args — fully deterministic.
    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkVaultCannotBeDrained"]))
        .failure()
        .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/ReentrancyDao.t.sol:ReentrancyDao
[FAIL: incomplete symbolic execution (RevertAll): all symbolic paths reverted] checkVaultCannotBeDrained() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

"#]]);
}

// ---------------------------------------------------------------------------
// tx.origin auth bypass.
// ---------------------------------------------------------------------------
// A contract gates a sensitive action on `tx.origin == owner` instead of
// `msg.sender == owner`. Any intermediary contract called by the owner can
// trigger the action — symbolic execution must find that path.
#[forgetest_init]
fn tx_origin_auth_bypass(prj: _, cmd: _) {
    prj.add_test(
        "TxOriginBypass.t.sol",
        r#"
import "forge-std/Test.sol";

contract Protected {
    address public owner;
    bool public triggered;

    constructor(address _owner) {
        owner = _owner;
    }

    function sensitive() external {
        // BUG: tx.origin check is bypassable by a malicious intermediary.
        require(tx.origin == owner, "not owner");
        triggered = true;
    }
}

contract Relay {
    function pull(Protected p) external {
        p.sensitive();
    }
}

contract TxOriginBypass is Test {
    function checkOnlyOwnerCanTrigger(address attacker, address owner) public {
        vm.assume(attacker != owner);
        vm.assume(attacker != address(0));
        vm.assume(owner != address(0));

        Protected p = new Protected(owner);
        Relay r = new Relay();

        // attacker calls relay, but tx.origin is owner — bug triggers.
        vm.prank(attacker, owner);
        r.pull(p);

        // Property: only owner should ever be able to set triggered.
        // BUG: the assertion fires.
        assert(!p.triggered());
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkOnlyOwnerCanTrigger",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/TxOriginBypass.t.sol:TxOriginBypass
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOnlyOwnerCanTrigger(address,address) ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

"#]]);
}

// ---------------------------------------------------------------------------
// ecrecover basic modeling — does the engine support symbolic ecrecover?
// ---------------------------------------------------------------------------
// Asks the solver to produce a signature that recovers to a specific address.
// If the engine models ecrecover symbolically, it should find a witness; if it
// abstracts it, this test will instead Stuck. Either way, the assertion is
// designed so a correct symbolic ecrecover produces a [FAIL] counterexample.
#[forgetest_init]
fn ecrecover_basic_modeling(prj: _, cmd: _) {
    prj.add_test(
        "EcrecoverBasic.t.sol",
        r#"
contract EcrecoverBasic {
    function checkEcrecoverNeverHitsZero(bytes32 h, uint8 v, bytes32 r, bytes32 s) public pure {
        address signer = ecrecover(h, v, r, s);
        // Property: a "valid" signature should never recover the zero address.
        // ecrecover returns 0 on malformed inputs, so a counterexample exists
        // trivially (e.g. v outside {27, 28}) — the engine must find one.
        assert(signer != address(0));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkEcrecoverNeverHitsZero",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/EcrecoverBasic.t.sol:EcrecoverBasic
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEcrecoverNeverHitsZero(bytes32,uint8,bytes32,bytes32) ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

"#]]);
}

// A model that only holds symbolically, here an opaque `ecrecover` result, can replay into a
// `require` that the concrete inputs fail before the assertion. Symbolic execution prunes that
// revert, so the replay does not confirm a counterexample, whether the test frame then fails by an
// assertion, an invalid opcode, a forbidden emit, or the fail slot. A `vm.expectRevert` or
// `vm.expectEmit` failure inside a call still confirms one when the test then reverts on the caught
// failure.
#[forgetest_init]
fn ecrecover_replay_revert_is_not_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "EcrecoverReplayRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract Verifier {
    function verify(bytes32 h, uint8 v, bytes32 r, bytes32 s, address who) external pure {
        require(who != address(0) && ecrecover(h, v, r, s) == who, "bad signature");
    }
}

contract Store {
    event Set(uint256 value);

    function noop() external {}
}

contract Picky {
    function f(uint256 x) external pure {
        if (x == 5) revert("other");
        revert("expected");
    }
}

contract EcrecoverReplayRevert is Test {
    event E(uint256 value);

    Verifier verifier;
    Picky picky;
    Store store;

    function setUp() public {
        verifier = new Verifier();
        picky = new Picky();
        store = new Store();
    }

    function checkAssertAfterSignature(bytes32 h, uint8 v, bytes32 r, bytes32 s, address who)
        public
        view
    {
        verifier.verify(h, v, r, s, who);
        assert(false);
    }

    function checkInvalidAfterSignature(bytes32 h, uint8 v, bytes32 r, bytes32 s, address who)
        public
        view
    {
        verifier.verify(h, v, r, s, who);
        assembly {
            invalid()
        }
    }

    /// forge-config: default.assertions_revert = false
    function checkSoftAssertAfterSignature(bytes32 h, uint8 v, bytes32 r, bytes32 s, address who)
        public
    {
        verifier.verify(h, v, r, s, who);
        vm.assertTrue(false);
    }

    function checkForbiddenEmitAfterSignature(bytes32 h, uint8 v, bytes32 r, bytes32 s, address who)
        public
    {
        verifier.verify(h, v, r, s, who);
        vm.expectEmit(uint64(0));
        emit E(1);
        emit E(1);
    }

    function checkCaughtExpectRevertMismatch(uint256 x) public {
        vm.expectRevert(bytes("expected"));
        (bool ok,) = address(picky).call(abi.encodeCall(Picky.f, (x)));
        require(ok);
    }

    function checkCaughtExpectEmitMismatch(uint256 v) public {
        vm.expectEmit();
        emit Store.Set(v);
        (bool ok,) = address(store).call(abi.encodeCall(Store.noop, ()));
        require(ok);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "EcrecoverReplayRevert"]))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: reverted outside the modeled failure] checkAssertAfterSignature(bytes32,uint8,bytes32,bytes32,address) ([METRICS])
[FAIL: EvmError: Revert; counterexample: 		[SENDER] [SENDER] calldata=0xac0d95b00000000000000000000000000000000000000000000000000000000000000000 args=[0]] checkCaughtExpectEmitMismatch(uint256) ([METRICS])
[FAIL: EvmError: Revert; counterexample: 		[SENDER] [SENDER] calldata=0x9454522d0000000000000000000000000000000000000000000000000000000000000005 args=[5]] checkCaughtExpectRevertMismatch(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: reverted outside the modeled failure] checkForbiddenEmitAfterSignature(bytes32,uint8,bytes32,bytes32,address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: reverted outside the modeled failure] checkInvalidAfterSignature(bytes32,uint8,bytes32,bytes32,address) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay: reverted outside the modeled failure] checkSoftAssertAfterSignature(bytes32,uint8,bytes32,bytes32,address) ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Solady-style `min`/`max` identities — linear small-library proof.
// ---------------------------------------------------------------------------
// Asserts that a ternary-based `min`/`max` over uint256 satisfies the
// expected ordering identities for all symbolic inputs. Linear/bitwise-only
// so Z3 proves it instantly. We deliberately avoid `mulDiv`-style nonlinear
// equivalence, which causes Z3 to return `unknown` even on uint8 inputs —
// that's a separate engine/solver capability to track.
#[forgetest_init]
fn solady_min_max_identities_pass(prj: _, cmd: _) {
    prj.add_test(
        "SoladyMinMax.t.sol",
        r#"
contract SoladyMinMax {
    function min(uint256 a, uint256 b) internal pure returns (uint256) {
        return a < b ? a : b;
    }

    function max(uint256 a, uint256 b) internal pure returns (uint256) {
        return a > b ? a : b;
    }

    function checkMinMaxIdentities(uint256 a, uint256 b) public pure {
        uint256 lo = min(a, b);
        uint256 hi = max(a, b);

        assert(lo <= a);
        assert(lo <= b);
        assert(hi >= a);
        assert(hi >= b);
        assert(lo == a || lo == b);
        assert(hi == a || hi == b);
        assert(lo + hi == a + b);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkMinMaxIdentities"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SoladyMinMax.t.sol:SoladyMinMax
[PASS] checkMinMaxIdentities(uint256,uint256) ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// EVM word-ring distributivity — nonlinear proof without overflow assumptions.
// ---------------------------------------------------------------------------
// Addition and multiplication form a ring modulo 2^256. This identity must hold even when any
// intermediate operation wraps; proving it exercises exact nonlinear algebra rather than an
// unbounded-integer approximation.
#[forgetest_init]
fn word_ring_distributivity_passes(prj: _, cmd: _) {
    prj.add_test(
        "WordRingDistributivity.t.sol",
        r#"
import "forge-std/Test.sol";

contract WordRingDistributivity is Test {
    function checkDistributivity(uint256 x, uint256 y, uint256 z) public pure {
        unchecked {
            assertEq((x + y) * z, x * z + y * z);
        }
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkDistributivity"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/WordRingDistributivity.t.sol:WordRingDistributivity
[PASS] checkDistributivity(uint256,uint256,uint256) ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Cancun transient storage (TLOAD / TSTORE).
// ---------------------------------------------------------------------------
// Verifies symbolic semantics: `TSTORE` is visible within a transaction but
// invisible across calls' state (in this minimal harness we just round-trip
// within one external call).
#[forgetest_init]
fn cancun_transient_storage(prj: _, cmd: _) {
    prj.add_test(
        "CancunTransient.t.sol",
        r#"
contract CancunTransient {
    function checkTloadAfterTstore(uint256 value) public {
        assembly {
            tstore(0x1234, value)
        }
        uint256 readBack;
        assembly {
            readBack := tload(0x1234)
        }
        assert(readBack == value);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkTloadAfterTstore"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/CancunTransient.t.sol:CancunTransient
[PASS] checkTloadAfterTstore(uint256) ([METRICS])
...
"#]]);
}

// With call isolation, each CALL or CREATE made by the test runs as its own
// transaction: it starts with empty transient storage, its transient writes end
// with it, and a CALL increments the test's nonce even when it fails. A
// STATICCALL is not isolated. Without isolation, every check passes.
#[forgetest_init]
fn symbolic_isolated_calls_are_transactions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicIsolation.t.sol",
        r#"
import "forge-std/Test.sol";

contract TStore {
    function set() external {
        assembly {
            tstore(0, 1)
        }
    }

    function get() external view returns (uint256 v) {
        assembly {
            v := tload(0)
        }
    }

    function probe() external returns (uint256) {
        return IsolationChecks(msg.sender).readT();
    }

    function peek() external view returns (uint256) {
        return IsolationChecks(msg.sender).readT();
    }

    function fail() external pure {
        revert();
    }
}

contract Ctor {
    uint256 public seen;

    constructor() {
        seen = IsolationChecks(msg.sender).readT();
    }
}

abstract contract IsolationChecks is Test {
    TStore t;

    function setUp() public {
        t = new TStore();
    }

    function readT() external view returns (uint256 v) {
        assembly {
            v := tload(0)
        }
    }

    function checkCalleeTransientPersists() public {
        t.set();
        assert(t.get() == 1);
    }

    function checkCalleeSeesTestTransient() public {
        assembly {
            tstore(0, 7)
        }
        assert(t.probe() == 7);
    }

    function checkConstructorSeesTestTransient() public {
        assembly {
            tstore(0, 7)
        }
        assert(new Ctor().seen() == 7);
    }

    function checkCallKeepsNonce() public {
        uint64 nonce = vm.getNonce(address(this));
        t.set();
        assert(vm.getNonce(address(this)) == nonce);
    }

    function checkRevertingCallKeepsNonce() public {
        uint64 nonce = vm.getNonce(address(this));
        (bool ok,) = address(t).call(abi.encodeCall(TStore.fail, ()));
        assert(!ok);
        assert(vm.getNonce(address(this)) == nonce);
    }

    function checkStaticCallSeesTestTransient() public {
        assembly {
            tstore(0, 7)
        }
        assert(t.peek() == 7);
    }

    function checkTestTransientSurvivesCall() public {
        assembly {
            tstore(0, 7)
        }
        t.set();
        uint256 v;
        assembly {
            v := tload(0)
        }
        assert(v == 7);
    }

    function checkUnderfundedCallKeepsNonce() public {
        uint64 nonce = vm.getNonce(address(this));
        (bool ok,) = address(t).call{value: address(this).balance + 1}("");
        assert(!ok);
        assert(vm.getNonce(address(this)) == nonce);
    }
}

contract SymbolicIsolation is IsolationChecks {}

/// forge-config: default.isolate = false
contract SymbolicNoIsolation is IsolationChecks {}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "^SymbolicIsolation$",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicIsolation.t.sol:SymbolicIsolation
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCallKeepsNonce() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCalleeSeesTestTransient() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCalleeTransientPersists() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkConstructorSeesTestTransient() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRevertingCallKeepsNonce() ([METRICS])
[PASS] checkStaticCallSeesTestTransient() ([METRICS])
[PASS] checkTestTransientSurvivesCall() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnderfundedCallKeepsNonce() ([METRICS])
Suite result: FAILED. 2 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicNoIsolation",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicIsolation.t.sol:SymbolicNoIsolation
[PASS] checkCallKeepsNonce() ([METRICS])
[PASS] checkCalleeSeesTestTransient() ([METRICS])
[PASS] checkCalleeTransientPersists() ([METRICS])
[PASS] checkConstructorSeesTestTransient() ([METRICS])
[PASS] checkRevertingCallKeepsNonce() ([METRICS])
[PASS] checkStaticCallSeesTestTransient() ([METRICS])
[PASS] checkTestTransientSurvivesCall() ([METRICS])
[PASS] checkUnderfundedCallKeepsNonce() ([METRICS])
Suite result: ok. 8 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// ---------------------------------------------------------------------------
// Shanghai PUSH0 opcode.
// ---------------------------------------------------------------------------
// Trivial sanity check that a contract using `PUSH0` is executable under the
// symbolic engine.
#[forgetest_init]
fn push0_shanghai(prj: _, cmd: _) {
    prj.add_test(
        "Push0Shanghai.t.sol",
        r#"
contract Push0Shanghai {
    function checkZeroIsZero() public pure {
        uint256 zero;
        assembly {
            // PUSH0 places a single zero on the stack.
            zero := 0
        }
        assert(zero == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkZeroIsZero"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/Push0Shanghai.t.sol:Push0Shanghai
[PASS] checkZeroIsZero() ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Byteswap involution — small-library bitwise proof.
// ---------------------------------------------------------------------------
// `swap(swap(x)) == x` for uint16, exercising shift + or composition under
// symbolic uint16. Linear/bitwise, so Z3 proves instantly. Replacement for
// the originally-proposed Solady log2 bit-hack, which is nonlinear and times
// out the solver in the same way mulDiv equivalence does.
#[forgetest_init]
fn byteswap_uint16_involution_passes(prj: _, cmd: _) {
    prj.add_test(
        "ByteswapInvolution.t.sol",
        r#"
contract ByteswapInvolution {
    function swap(uint16 x) internal pure returns (uint16) {
        return (x >> 8) | (x << 8);
    }

    function checkInvolution(uint16 x) public pure {
        assert(swap(swap(x)) == x);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkInvolution"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/ByteswapInvolution.t.sol:ByteswapInvolution
[PASS] checkInvolution(uint16) ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Cancun MCOPY — symbolic memory copy.
// ---------------------------------------------------------------------------
// Verifies that MCOPY (Cancun-era memory-to-memory copy opcode) round-trips
// a symbolic word through scratch memory correctly.
#[forgetest_init]
fn mcopy_cancun_roundtrip(prj: _, cmd: _) {
    prj.add_test(
        "McopyCancun.t.sol",
        r#"
contract McopyCancun {
    function checkMcopyRoundtrip(bytes32 word) public pure {
        bytes32 read;
        assembly {
            let src := mload(0x40)
            let dst := add(src, 0x20)
            mstore(src, word)
            mcopy(dst, src, 32)
            read := mload(dst)
        }
        assert(read == word);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkMcopyRoundtrip"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/McopyCancun.t.sol:McopyCancun
[PASS] checkMcopyRoundtrip(bytes32) ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Cancun BLOBHASH / BLOBBASEFEE — opcode accessibility.
// ---------------------------------------------------------------------------
// Sanity check that both Cancun blob opcodes execute under symbolic
// execution. We don't assert specific values (those depend on context);
// only that they're not rejected as unsupported.
#[forgetest_init]
fn cancun_blob_opcodes_accessible(prj: _, cmd: _) {
    prj.add_test(
        "CancunBlobOps.t.sol",
        r#"
contract CancunBlobOps {
    // The engine currently treats a symbolic BLOBHASH index as unsupported
    // (`Stuck`), so we hard-code the index. This still exercises the opcode
    // and the BLOBBASEFEE read.
    function checkBlobOpcodes() public view {
        bytes32 h;
        uint256 fee;
        assembly {
            h := blobhash(0)
            fee := blobbasefee()
        }
        // No semantic assertion; just keep the values live so the engine has
        // to actually execute the opcodes.
        assert(uint256(h) | fee | 1 != 0);
    }

    // A constant index past the blob list reads zero, also when it does not fit in `usize`.
    function checkBlobHashPastListIsZero() public view {
        bytes32 h;
        assembly {
            h := blobhash(shl(64, 1))
        }
        assert(h == 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkBlob"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/CancunBlobOps.t.sol:CancunBlobOps
[PASS] checkBlobHashPastListIsZero() ([METRICS])
[PASS] checkBlobOpcodes() ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Istanbul CHAINID / SELFBALANCE — opcode accessibility.
// ---------------------------------------------------------------------------
#[forgetest_init]
fn istanbul_chainid_selfbalance(prj: _, cmd: _) {
    prj.add_test(
        "IstanbulOps.t.sol",
        r#"
contract IstanbulOps {
    function checkChainIdAndSelfBalance() public view {
        uint256 chain;
        uint256 bal;
        assembly {
            chain := chainid()
            bal := selfbalance()
        }
        // Same self-balance equivalence the EVM guarantees.
        assert(bal == address(this).balance);
        assert(chain == block.chainid);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkChainIdAndSelfBalance"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/IstanbulOps.t.sol:IstanbulOps
[PASS] checkChainIdAndSelfBalance() ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// SDIV signed-overflow corner case — `MIN_INT256 / -1` returns `MIN_INT256`.
// ---------------------------------------------------------------------------
// Per EVM spec, signed division has no real overflow: dividing the most-
// negative int256 by -1 wraps back to itself. Symbolic engine must model
// this exactly.
#[forgetest_init]
fn sdiv_min_int_overflow_semantics(prj: _, cmd: _) {
    prj.add_test(
        "SdivMinInt.t.sol",
        r#"
contract SdivMinInt {
    function checkSdivMinByNegOne() public pure {
        int256 a = type(int256).min;
        int256 b = -1;
        int256 r;
        assembly {
            r := sdiv(a, b)
        }
        // EVM spec: SDIV(MIN_INT, -1) == MIN_INT.
        assert(r == type(int256).min);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkSdivMinByNegOne"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SdivMinInt.t.sol:SdivMinInt
[PASS] checkSdivMinByNegOne() ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// EXP small bounded — engine handles modular exponentiation.
// ---------------------------------------------------------------------------
// We deliberately keep base and exponent both bounded so the engine can
// concretely unroll. This is the smallest non-trivial EXP check that won't
// time out the solver (full nonlinear EXP equivalence is out of scope, the
// same way mulDiv equivalence is).
#[forgetest_init]
fn exp_small_bounded(prj: _, cmd: _) {
    prj.add_test(
        "ExpSmallBounded.t.sol",
        r#"
import "forge-std/Test.sol";

contract ExpSmallBounded is Test {
    function checkExpSmall(uint8 e) public pure {
        vm.assume(e <= 4);
        uint256 r;
        assembly {
            r := exp(2, e)
        }
        // 2 ** e for e in [0, 4] enumerates {1, 2, 4, 8, 16}.
        assert(r == (uint256(1) << e));
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-test", "checkExpSmall"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/ExpSmallBounded.t.sol:ExpSmallBounded
[PASS] checkExpSmall(uint8) ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Pranked CALL value transfers debit the effective caller.
// ---------------------------------------------------------------------------
#[forgetest_init]
fn pranked_value_transfer_roundtrip(prj: _, cmd: _) {
    prj.add_test(
        "PrankedValueTransfer.t.sol",
        r#"
import "forge-std/Test.sol";

contract WrappedEther {
    mapping(address => uint256) public balanceOf;

    function deposit() external payable {
        balanceOf[msg.sender] += msg.value;
    }

    function withdraw(uint256 amount) external {
        balanceOf[msg.sender] -= amount;
        (bool success,) = payable(msg.sender).call{value: amount}("");
        require(success);
    }
}

contract PrankedValueTransfer is Test {
    address constant ALICE = address(0xA11CE);
    WrappedEther weth;

    function setUp() public {
        weth = new WrappedEther();
    }

    function checkDepositWithdrawRoundtrip(uint96 amount) public {
        vm.deal(ALICE, amount);
        uint256 preEthBalance = ALICE.balance;

        vm.prank(ALICE);
        weth.deposit{value: amount}();

        vm.prank(ALICE);
        weth.withdraw(amount);

        assertEq(ALICE.balance, preEthBalance);
    }
}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkDepositWithdrawRoundtrip",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/PrankedValueTransfer.t.sol:PrankedValueTransfer
[PASS] checkDepositWithdrawRoundtrip(uint96) ([METRICS])
...
"#]]);
}

#[forgetest_init]
fn pranked_self_value_transfer(prj: _, cmd: _) {
    prj.add_test(
        "PrankedSelfValueTransfer.t.sol",
        r#"
import "forge-std/Test.sol";

contract PrankedSelfValueTransfer is Test {
    address constant ALICE = address(0xA11CE);

    function checkSelfTransferPreservesBalance(uint96 amount) public {
        vm.deal(ALICE, amount);

        vm.prank(ALICE);
        (bool ok,) = ALICE.call{value: amount}("");

        assertTrue(ok);
        assertEq(ALICE.balance, amount);
    }
}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkSelfTransferPreservesBalance",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/PrankedSelfValueTransfer.t.sol:PrankedSelfValueTransfer
[PASS] checkSelfTransferPreservesBalance(uint96) ([METRICS])
...
"#]]);
}

// Short-circuit operators and ternaries compile into forward branches whose arms only compute
// stack words. A role check that runs a few of them per lookup multiplies the paths of every call
// that checks several roles, so the executor merges such branches instead of forking on them.
#[forgetest_init]
fn merges_pure_branch_diamonds_in_role_checks(prj: _, cmd: _) {
    prj.add_test(
        "RoleManager.t.sol",
        r#"
import "forge-std/Test.sol";

contract RoleManager {
    struct Access {
        uint48 since;
        uint112 delay;
    }

    struct Role {
        mapping(address => Access) members;
        uint64 admin;
        uint64 guardian;
    }

    uint64 constant ADMIN_ROLE = 0;
    uint64 constant PUBLIC_ROLE = type(uint64).max;

    mapping(uint64 => Role) roles;
    mapping(address => mapping(bytes4 => uint64)) targetRoles;
    mapping(address => address) parents;
    mapping(bytes32 => uint48) public schedules;

    function operationId(address caller, address target, bytes4 selector) public pure returns (bytes32) {
        return keccak256(abi.encode(caller, target, selector));
    }

    function roleGuardian(uint64 roleId) public view returns (uint64) {
        return roles[roleId].guardian;
    }

    function targetRole(address target, bytes4 selector) public view returns (uint64) {
        return targetRoles[target][selector];
    }

    function parentOf(address target) public view returns (address) {
        return parents[target];
    }

    function hasRole(uint64 roleId, address account) public view returns (bool isMember, uint32 executionDelay) {
        if (roleId == PUBLIC_ROLE) return (true, 0);
        Access storage access = roles[roleId].members[account];
        uint48 since = access.since;
        uint112 delay = access.delay;
        uint48 effect = uint48(delay >> 64);
        executionDelay = effect <= block.timestamp ? uint32(delay >> 32) : uint32(delay);
        isMember = since != 0 && since <= block.timestamp;
    }

    function canCancel(address caller, address target, bytes4 selector) internal view returns (bool) {
        if (caller == msg.sender) return true;
        (bool isAdmin,) = hasRole(ADMIN_ROLE, msg.sender);
        (bool isGuardian,) = hasRole(roleGuardian(targetRole(target, selector)), msg.sender);
        if (isAdmin || isGuardian) return true;
        address parent = parents[target];
        if (parent == address(0)) return false;
        uint64 parentRole = targetRole(parent, selector);
        if (parentRole == ADMIN_ROLE) return false;
        (bool isParentGuardian,) = hasRole(roleGuardian(parentRole), msg.sender);
        return isParentGuardian;
    }

    function cancel(address caller, address target, bytes4 selector) external {
        bytes32 id = operationId(caller, target, selector);
        require(schedules[id] != 0, "not scheduled");
        require(canCancel(caller, target, selector), "unauthorized");
        delete schedules[id];
    }
}

contract RoleManagerTest is Test {
    RoleManager manager;

    function setUp() public {
        manager = new RoleManager();
        vm.setArbitraryStorage(address(manager));
    }

    /// forge-config: default.symbolic.max_paths = 512
    function checkParentGuardianCancels(address sender, address caller, address target, bytes4 selector) public {
        bytes32 id = manager.operationId(caller, target, selector);
        vm.assume(manager.schedules(id) != 0);
        address parent = manager.parentOf(target);
        vm.assume(parent != address(0));
        uint64 parentRole = manager.targetRole(parent, selector);
        vm.assume(parentRole != 0);
        (bool isGuardian,) = manager.hasRole(manager.roleGuardian(parentRole), sender);
        vm.assume(isGuardian);

        vm.prank(sender);
        manager.cancel(caller, target, selector);

        assert(manager.schedules(id) == 0);
    }

    /// forge-config: default.symbolic.max_paths = 256
    function checkGuardianCancels(address sender, address caller, address target, bytes4 selector) public {
        bytes32 id = manager.operationId(caller, target, selector);
        vm.assume(manager.schedules(id) != 0);
        (bool isGuardian,) = manager.hasRole(manager.roleGuardian(manager.targetRole(target, selector)), sender);
        vm.assume(isGuardian);

        vm.prank(sender);
        manager.cancel(caller, target, selector);

        assert(manager.schedules(id) == 0);
    }

    /// forge-config: default.symbolic.max_paths = 256
    function checkUnauthorizedCancelReverts(address sender, address caller, address target, bytes4 selector) public {
        bytes32 id = manager.operationId(caller, target, selector);
        vm.assume(manager.schedules(id) != 0);
        vm.assume(caller != sender);
        (bool isAdmin,) = manager.hasRole(0, sender);
        (bool isGuardian,) = manager.hasRole(manager.roleGuardian(manager.targetRole(target, selector)), sender);
        vm.assume(!isAdmin && !isGuardian);
        vm.assume(manager.parentOf(target) == address(0));

        vm.prank(sender);
        (bool ok,) = address(manager).call(abi.encodeCall(manager.cancel, (caller, target, selector)));

        assert(!ok);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "RoleManagerTest"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/RoleManager.t.sol:RoleManagerTest
[PASS] checkGuardianCancels(address,address,address,bytes4) ([METRICS])
[PASS] checkParentGuardianCancels(address,address,address,bytes4) ([METRICS])
[PASS] checkUnauthorizedCancelReverts(address,address,address,bytes4) ([METRICS])
...
"#]]);
}

// A ternary whose arms are distinct constants keeps forking, so a value that is concrete on every
// path, such as an allocation size, stays concrete, also when the constants are `0` and `1`, and so
// does a ternary on the remaining gas, which a model cannot assign. A ternary over words does not
// fork, also when it runs in a loop.
#[forgetest_init]
fn constant_ternary_stays_concrete(prj: _, cmd: _) {
    prj.add_test(
        "ConstantTernary.t.sol",
        r#"
import "forge-std/Test.sol";

contract ConstantTernary is Test {
    function checkConstantTernaryLength(bool c) public pure {
        uint256 n = c ? 2 : 3;
        uint256[] memory xs = new uint256[](n);
        assert(xs.length == n);
    }

    /// forge-config: default.symbolic.max_paths = 8
    function checkTernaryInLoop(uint256 x, uint8 a, uint8 b) public pure {
        uint256 acc;
        for (uint256 i; i < 4; i++) {
            acc += (x >> i) & 1 == 1 ? a : b;
        }
        assert(acc <= 4 * uint256(type(uint8).max));
    }

    function checkGasTernary(uint256 a, uint256 b) public view {
        uint256 x = gasleft() > 100000 ? a : b;
        assert(x == a || x == b);
    }

    function checkZeroOneTernaryLength(uint256 x) public pure {
        uint256 n = x > 5 ? 1 : 0;
        uint256[] memory xs = new uint256[](n);
        uint256[] memory ys = new uint256[](n);
        assertEq(xs, ys);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "ConstantTernary"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/ConstantTernary.t.sol:ConstantTernary
[PASS] checkConstantTernaryLength(bool) ([METRICS])
[PASS] checkGasTernary(uint256,uint256) ([METRICS])
[PASS] checkTernaryInLoop(uint256,uint8,uint8) ([METRICS])
[PASS] checkZeroOneTernaryLength(uint256) ([METRICS])
...
"#]]);
}

// A ternary forks when the path constraints already decide what a fork would see. Arms that
// earlier checks fixed to constants stay concrete for an opcode that needs a concrete operand,
// and an arm that a fixed condition rules out does not count against the depth limit, which here
// leaves room for the arm that runs but not for the longer one. An earlier order comparison of the
// same two words decides the condition too, also when one side compares them masked to a width the
// path already bounds them below.
#[forgetest_init]
fn constrained_ternary_forks(prj: _, cmd: _) {
    prj.add_test(
        "ConstrainedTernary.t.sol",
        r#"
contract ConstrainedTernary {
    function checkConstrainedTernaryIndex(bool c, uint256 a, uint256 b) public view {
        if (a != 0) return;
        if (b != 1) return;
        assert(blobhash(c ? a : b) == bytes32(0));
    }

    /// forge-config: default.symbolic.max_depth = 195
    function checkUnreachableArmDepth(uint256 x, uint256 a) public pure {
        if (x != 0) return;
        uint256 y;
        unchecked {
            y = x == 0 ? a : (((a + 700) * 55 + 99) ^ 800) + 99;
        }
        assert(y == a);
    }

    /// forge-config: default.symbolic.max_depth = 211
    function checkOrderFromReturnDepth(uint256 a, uint256 b) public pure {
        if (a >= b) return;
        uint256 y;
        unchecked {
            y = a > b ? (((a + 700) * 55 + 99) ^ 800) + 99 : a;
        }
        assert(y == a);
    }

    /// forge-config: default.symbolic.max_depth = 215
    function checkOrderFromBranchDepth(uint256 a, uint256 b) public pure {
        if (a < b) {
            uint256 y;
            unchecked {
                y = a > b ? (((a + 700) * 55 + 99) ^ 800) + 99 : a;
            }
            assert(y == a);
        }
    }

    /// forge-config: default.symbolic.max_depth = 210
    function checkReversedOrderDepth(uint256 a, uint256 b) public pure {
        if (a >= b) return;
        uint256 y;
        unchecked {
            y = b > a ? a : (((a + 700) * 55 + 99) ^ 800) + 99;
        }
        assert(y == a);
    }

    /// forge-config: default.symbolic.max_depth = 228
    function checkMaskedOrderDepth(uint256 a, uint256 b) public pure {
        if (a >= 1 << 160 || b >= 1 << 160 || a >= b) return;
        uint256 y;
        unchecked {
            y = uint160(a) > uint160(b) ? ((((a + 700) * 55 + 99) ^ 800) + 99) : a;
        }
        assert(y == a);
    }

    /// forge-config: default.symbolic.max_depth = 227
    function checkMaskedFactDepth(uint256 a, uint256 b) public pure {
        if (a >= 1 << 160 || b >= 1 << 160 || uint160(a) >= uint160(b)) return;
        uint256 y;
        unchecked {
            y = a > b ? ((((a + 700) * 55 + 99) ^ 800) + 99) : a;
        }
        assert(y == a);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "ConstrainedTernary"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/ConstrainedTernary.t.sol:ConstrainedTernary
[PASS] checkConstrainedTernaryIndex(bool,uint256,uint256) ([METRICS])
[PASS] checkMaskedFactDepth(uint256,uint256) ([METRICS])
[PASS] checkMaskedOrderDepth(uint256,uint256) ([METRICS])
[PASS] checkOrderFromBranchDepth(uint256,uint256) ([METRICS])
[PASS] checkOrderFromReturnDepth(uint256,uint256) ([METRICS])
[PASS] checkReversedOrderDepth(uint256,uint256) ([METRICS])
[PASS] checkUnreachableArmDepth(uint256,uint256) ([METRICS])
...
"#]]);
}

// A merged ternary whose operands become fixed only after the merge, or under its own branch
// condition, splits on its condition when it reaches an opcode or cheatcode that needs or benefits
// from a concrete operand, such as `BLOBHASH`, a storage key, a memory allocation length,
// `svm.createBytes`/`svm.createString`, or `vm.mockCall`/`vm.mockCallRevert`. A query that compares
// words from both arms of one merged swap is refuted under each value of its condition without an
// SMT call, while a mismatch under one value still gives a counterexample.
#[forgetest_init]
fn post_merge_constrained_ternary_splits(prj: _, cmd: _) {
    prj.add_test(
        "PostMergeTernary.t.sol",
        r#"
import "forge-std/Test.sol";

interface SvmSized {
    function createBytes(uint256 len, string calldata name) external returns (bytes memory);
    function createString(uint256 len, string calldata name) external returns (string memory);
}

contract PostMergeTernary is Test {
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
    mapping(address => uint256) values;

    function checkPostMergeTernaryIndex(bool c, uint256 a, uint256 b) public view {
        uint256 i = c ? a : b;
        if (a != 0) return;
        if (b != 1) return;
        assert(blobhash(i) == bytes32(0));
    }

    function checkPostMergeTernaryStorageKey(bool c, address a, address b) public view {
        address key = c ? a : b;
        if (a != address(0x1234)) return;
        if (b != address(0x5678)) return;
        assert(values[key] == 0);
    }

    function checkPostMergeZeroConditionIndex(uint256 x, uint256 y) public view {
        uint256 i;
        unchecked {
            i = x == 0 ? x + 1 : y;
        }
        if (y != 2) return;
        assert(blobhash(i) == bytes32(0));
    }

    function checkPostMergeTernaryLength(bool c, uint256 a, uint256 b) public pure {
        uint256 n = c ? a : b;
        if (a != 0) return;
        if (b != 1) return;
        uint256[] memory xs = new uint256[](n);
        uint256[] memory ys = new uint256[](n);
        assert(xs.length == ys.length);
    }

    function checkSingleConstantArmKeyBeforeBranch(uint256 x, address a) public view {
        address key = x > 5 ? a : address(0x1234);
        uint256 v = values[key];
        if (x <= 5) assert(v == 0);
    }

    function checkPostMergeSvmCreateBytesLength(bool c, uint256 n, uint256 m) public {
        uint256 len = c ? n : m;
        if (n != 2) return;
        if (m != 3) return;
        bytes memory data = SvmSized(SVM_ADDRESS).createBytes(len, "b");
        assert(data.length == len);
    }

    function checkPostMergeSvmCreateStringLength(bool c, uint256 n, uint256 m) public {
        uint256 len = c ? n : m;
        if (n != 2) return;
        if (m != 3) return;
        string memory text = SvmSized(SVM_ADDRESS).createString(len, "s");
        assert(bytes(text).length == len);
    }

    function checkPostMergeMockCallCallee(bool c, address a, address b) public {
        address callee = c ? a : b;
        if (a != address(0x1234)) return;
        if (b != address(0x5678)) return;
        vm.mockCall(callee, bytes(hex"11223344"), abi.encode(uint256(42)));
        (bool ok, bytes memory ret) = callee.staticcall(hex"11223344");
        assert(ok && abi.decode(ret, (uint256)) == 42);
    }

    function checkPostMergeMockCallRevertCallee(bool c, address a, address b) public {
        address callee = c ? a : b;
        if (a != address(0x1234)) return;
        if (b != address(0x5678)) return;
        vm.mockCallRevert(callee, bytes(hex"11223344"), bytes(hex"deadbeef"));
        (bool ok,) = callee.staticcall(hex"11223344");
        assert(!ok);
    }
}

contract PostMergeDistance {
    /// forge-config: default.symbolic.max_solver_queries = 5
    function checkMergedSwapDistance(uint160 a, uint160 b) public pure {
        (uint160 lower, uint160 upper) = (a, b);
        if (lower > upper) (lower, upper) = (upper, lower);
        uint256 distance;
        unchecked {
            distance = a > b ? a - b : b - a;
        }
        assert(upper - lower == distance);
    }

    function checkMergedSwapDistanceOffByOne(uint160 a, uint160 b) public pure {
        (uint160 lower, uint160 upper) = (a, b);
        if (lower > upper) (lower, upper) = (upper, lower);
        uint256 distance;
        unchecked {
            distance = a > b ? a - b : b - a + 1;
        }
        assert(upper - lower == distance);
    }
}
"#,
    );

    assert_symbolic(cmd.args(["test", "--symbolic", "--match-contract", "PostMergeTernary"]))
        .success()
        .stdout_eq(str![[r#"
...
Ran 9 tests for test/PostMergeTernary.t.sol:PostMergeTernary
[PASS] checkPostMergeMockCallCallee(bool,address,address) ([METRICS])
[PASS] checkPostMergeMockCallRevertCallee(bool,address,address) ([METRICS])
[PASS] checkPostMergeSvmCreateBytesLength(bool,uint256,uint256) ([METRICS])
[PASS] checkPostMergeSvmCreateStringLength(bool,uint256,uint256) ([METRICS])
[PASS] checkPostMergeTernaryIndex(bool,uint256,uint256) ([METRICS])
[PASS] checkPostMergeTernaryLength(bool,uint256,uint256) ([METRICS])
[PASS] checkPostMergeTernaryStorageKey(bool,address,address) ([METRICS])
[PASS] checkPostMergeZeroConditionIndex(uint256,uint256) ([METRICS])
[PASS] checkSingleConstantArmKeyBeforeBranch(uint256,address) ([METRICS])
...
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-contract",
        "PostMergeDistance",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/PostMergeTernary.t.sol:PostMergeDistance
[PASS] checkMergedSwapDistance(uint160,uint160) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMergedSwapDistanceOffByOne(uint160,uint160) ([METRICS])
...
"#]]);
}

// ---------------------------------------------------------------------------
// Paths that leave a pure loop through its exit are merged.
// ---------------------------------------------------------------------------
// Each digit loop forks once per iteration count, so two of them exceed a 64-path budget. A run
// that exceeds the budget runs once more with the loop exits merged into one path whose stack
// selects each iteration's words by its branch conditions, while the reverting iterations stay
// separate paths. Merging must keep the verdicts of forking: true properties pass and false ones
// keep a replayed counterexample, also over the packed word a callee stores and over a quotient
// whose folded divisor exceeds every word. A loop bound or a loop body that writes storage keeps
// forking, and a loop that would iterate too often for one region forks within one more timeout.
#[forgetest_init]
fn loop_exit_merge(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoopExits.t.sol",
        r#"

library Compact {
    error Inexact(uint256 amount);

    // The digit loop leaves through its exit or through the revert, after up to 13 iterations.
    function pack(uint256 amount) internal pure returns (uint32) {
        uint256 coefficient = amount;
        uint256 scale;
        while (coefficient >= 1 << 24) {
            if (coefficient % 10 != 0) revert Inexact(amount);
            coefficient /= 10;
            ++scale;
        }
        return uint32(coefficient << 8 | scale);
    }
}

// The quotient is zero after three iterations, once the divisor exceeds every word.
library Chunks {
    function count(uint256 x) internal pure returns (uint256 n) {
        while (x != 0) {
            x /= 1e30;
            ++n;
        }
    }
}

library Count {
    // Forks once per value of `v`, far more often than a region may iterate.
    function countDown(uint256 v) internal pure returns (uint256 n) {
        unchecked {
            while (v != 0) {
                --v;
                ++n;
            }
        }
    }
}

contract Caps {
    mapping(uint256 id => uint64) public packed;
    mapping(address account => uint256) public balanceOf;
    uint256 public divisions;
    bool internal immutable BUGGY;

    constructor(bool buggy) {
        BUGGY = buggy;
    }

    function setCaps(uint256 id, uint64 supplyCap, uint64 borrowCap) external {
        uint32 s = Compact.pack(supplyCap);
        uint32 b = Compact.pack(borrowCap);
        packed[id] = uint64(s) << 32 | b;
        if (BUGGY && uint8(s) == 3 && uint8(b) == 5) balanceOf[msg.sender] += 1;
    }

    // Counts its divisions in storage, so the loop body is not pure.
    function setCountedCaps(uint256 id, uint64 supplyCap, uint64 borrowCap) external {
        packed[id] = uint64(countedPack(supplyCap)) << 32 | countedPack(borrowCap);
    }

    function countedPack(uint256 coefficient) internal returns (uint32) {
        uint256 scale;
        while (coefficient >= 1 << 24) {
            if (coefficient % 10 != 0) revert();
            coefficient /= 10;
            ++scale;
            ++divisions;
        }
        return uint32(coefficient << 8 | scale);
    }
}

contract SymbolicLoopExits {
    Caps internal caps = new Caps(false);
    Caps internal buggy = new Caps(true);

    function checkBalancesUnchanged(uint256 id, uint64 supplyCap, uint64 borrowCap, address who) external {
        uint256 before = caps.balanceOf(who);
        caps.setCaps(id, supplyCap, borrowCap);
        assert(caps.balanceOf(who) == before);
    }

    function checkBuggyBalancesUnchanged(uint256 id, uint64 supplyCap, uint64 borrowCap, address who) external {
        uint256 before = buggy.balanceOf(who);
        buggy.setCaps(id, supplyCap, borrowCap);
        assert(buggy.balanceOf(who) == before);
    }

    function checkCoefficientFits(uint256 id, uint64 supplyCap, uint64 borrowCap) external {
        caps.setCaps(id, supplyCap, borrowCap);
        uint64 packed = caps.packed(id);
        assert(uint32(packed) >> 8 < 1 << 24 && uint32(packed >> 32) >> 8 < 1 << 24);
    }

    function checkScaleNeverFour(uint256 id, uint64 supplyCap, uint64 borrowCap) external {
        caps.setCaps(id, supplyCap, borrowCap);
        assert(uint8(caps.packed(id)) != 4);
    }

    // The packed caps of 2e10 and 3e15.
    function checkPackedWordUnreachable(uint256 id, uint64 supplyCap, uint64 borrowCap) external {
        caps.setCaps(id, supplyCap, borrowCap);
        assert(caps.packed(id) != (uint64(2000000 << 8 | 4) << 32 | (3000000 << 8 | 9)));
    }

    function checkChunksAtMostThree(uint64 supplyCap, uint64 borrowCap, uint256 x) external pure {
        Compact.pack(supplyCap);
        Compact.pack(borrowCap);
        assert(Chunks.count(x) <= 3);
    }

    function checkChunksNeverThree(uint64 supplyCap, uint64 borrowCap, uint256 x) external pure {
        uint32 s = Compact.pack(supplyCap);
        uint32 b = Compact.pack(borrowCap);
        assert(uint8(s) != 9 || uint8(b) != 9 || Chunks.count(x) != 3);
    }

    /// forge-config: default.symbolic.timeout = 10
    function checkCountDown(uint16 a, uint16 b) external pure {
        assert(Count.countDown(a) == a && Count.countDown(b) == b);
    }

    /// forge-config: default.symbolic.loop = 16
    function checkBoundedLoopBalancesUnchanged(uint256 id, uint64 supplyCap, uint64 borrowCap, address who)
        external
    {
        uint256 before = caps.balanceOf(who);
        caps.setCaps(id, supplyCap, borrowCap);
        assert(caps.balanceOf(who) == before);
    }

    function checkCountedBalancesUnchanged(uint256 id, uint64 supplyCap, uint64 borrowCap, address who) external {
        uint256 before = caps.balanceOf(who);
        caps.setCountedCaps(id, supplyCap, borrowCap);
        assert(caps.balanceOf(who) == before);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--symbolic-width",
        "64",
        "--match-contract",
        "SymbolicLoopExits",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 10 tests for test/SymbolicLoopExits.t.sol:SymbolicLoopExits
[PASS] checkBalancesUnchanged(uint256,uint64,uint64,address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic path limit exceeded] checkBoundedLoopBalancesUnchanged(uint256,uint64,uint64,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBuggyBalancesUnchanged(uint256,uint64,uint64,address) ([METRICS])
[PASS] checkChunksAtMostThree(uint64,uint64,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkChunksNeverThree(uint64,uint64,uint256) ([METRICS])
[PASS] checkCoefficientFits(uint256,uint64,uint64) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic path limit exceeded (64)] checkCountDown(uint16,uint16) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic path limit exceeded] checkCountedBalancesUnchanged(uint256,uint64,uint64,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPackedWordUnreachable(uint256,uint64,uint64) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkScaleNeverFour(uint256,uint64,uint64) ([METRICS])
Suite result: FAILED. 3 passed; 7 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A loop stays eligible for merging after a state that leaves it on one path only, here a call
// whose argument allows no iteration, so the two calls after it still merge. A loop whose last
// JUMPI falls off the end of the code is a pure loop like one that a STOP follows.
#[forgetest_init]
fn loop_exit_merge_contexts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoopContexts.t.sol",
        r#"
import "forge-std/Test.sol";

library Digits {
    function count(uint256 x) internal pure returns (uint256 n) {
        while (x != 0) {
            x /= 10;
            ++n;
        }
    }
}

contract SymbolicLoopContexts is Test {
    address internal constant TARGET = address(0xC0DE);

    // Divides each of its two calldata words by ten until it is zero, in two loops whose JUMPIs
    // jump back while the quotient is not zero. The second JUMPI is the last byte of the code.
    function setUp() public {
        vm.etch(TARGET, hex"6020355f355b600a900480600557505b600a900480600f57");
    }

    function checkDigitsAfterSingleExit(uint8 zero, uint8 a, uint8 b) external pure {
        if (zero != 0) return;
        uint256 none = Digits.count(zero);
        uint256 first = Digits.count(a);
        uint256 second = Digits.count(b);
        assert(none == 0 && first <= 3 && second <= 3);
    }

    function checkLoopsBeforeCodeEnd(uint8 a, uint8 b) external {
        (bool ok,) = TARGET.call(abi.encode(a, b));
        assert(ok);
    }
}
"#,
    );

    assert_symbolic(cmd.args([
        "test",
        "--symbolic",
        "--symbolic-width",
        "5",
        "--match-contract",
        "SymbolicLoopContexts",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicLoopContexts.t.sol:SymbolicLoopContexts
[PASS] checkDigitsAfterSingleExit(uint8,uint8,uint8) ([METRICS])
[PASS] checkLoopsBeforeCodeEnd(uint8,uint8) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The first pass exceeds the path budget inside the callee before it completes a path, and the
// second pass fails on its first path, which the reported path count includes.
#[forgetest_init]
fn loop_exit_merge_counterexample_paths(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoopPaths.t.sol",
        r#"
contract DigitCounter {
    function digits(uint8 a, uint8 b) external pure returns (uint256) {
        return count(a) + count(b);
    }

    function count(uint256 x) internal pure returns (uint256 n) {
        while (x != 0) {
            x /= 10;
            ++n;
        }
    }
}

contract SymbolicLoopPaths {
    DigitCounter internal counter = new DigitCounter();

    function checkFailsAfterMergedCallee(uint8 a, uint8 b) external view {
        counter.digits(a, b);
        assert(false);
    }
}
"#,
    );

    // Unlike `[METRICS]`, the redaction of the solver metrics keeps the path count.
    cmd.args(["test", "--symbolic", "--symbolic-width", "3", "--match-contract", "SymbolicLoopPaths"])
        .assert_with(&[
            ("[SOLVER_METRICS]", r"queries: \d+(?:, smt: \d+, sat: \d+ \(\d+ cached\), models: \d+ \(\d+ cached\), hard-arith: \d+, solver: \d+ms)?"),
            ("[SENDER]", r"(?:sender=|addr=(?:\[[^\]]+\])?)0x[0-9a-fA-F]{40}"),
            ("[CALLDATA]", r"calldata=0x[0-9a-fA-F]+"),
            ("[ARGS]", r"args=\[(?:[^\[\]]|\[[^\]]*\])*\]"),
        ])
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicLoopPaths.t.sol:SymbolicLoopPaths
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFailsAfterMergedCallee(uint8,uint8) (paths: 1, [SOLVER_METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}
