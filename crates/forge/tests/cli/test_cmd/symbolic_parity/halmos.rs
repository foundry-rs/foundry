use super::{assert_symbolic, json_test_result, symbolic_test, symbolic_test_json};
use foundry_test_utils::forgetest_init;

// ---------------------------------------------------------------------------
// MakerDAO MiniVat — linear smoke version.
// ---------------------------------------------------------------------------
// Stand-in for https://github.com/a16z/halmos/blob/main/examples/invariants/src/MiniVat.sol
// that drops `rate`/`Art` and reduces the invariant to `urn == debt`. Every
// mutation moves them by the same scalar so the engine has nothing to do
// beyond confirming two identical `+=`/`-=` produce equal state. Kept to
// exercise the symbolic invariant harness on a trivially preserved property;
// the canonical Fundamental Equation of DAI variant lives below.
#[forgetest_init]
fn minivat_linear_smoke_parity(prj: _, cmd: _) {
    // A concrete fuzz fallback must not satisfy this symbolic parity test.
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "MiniVatLinear.t.sol",
        r#"
import "forge-std/Test.sol";

contract MiniVat {
    uint256 public urn;
    uint256 public debt;

    function frob(uint8 amt) external {
        unchecked {
            urn += amt;
            debt += amt;
        }
    }

    function repay(uint8 amt) external {
        if (urn < amt) return;
        unchecked {
            urn -= amt;
            debt -= amt;
        }
    }
}

contract MiniVatLinear is Test {
    MiniVat vat;

    function setUp() public {
        vat = new MiniVat();
        targetContract(address(vat));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.symbolic.width = 2048
    function invariant_debtEqualsUrn() public view {
        assertEq(vat.urn(), vat.debt());
    }
}
"#,
    );

    let output = cmd
        .args(symbolic_test_json("invariant_debtEqualsUrn"))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_debtEqualsUrn()");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
}

// ---------------------------------------------------------------------------
// MakerDAO MiniVat — Fundamental Equation of DAI.
// ---------------------------------------------------------------------------
// Faithful port of https://github.com/a16z/halmos/blob/main/examples/invariants/test/MiniVat.t.sol
// proving `debt == Art * rate` across arbitrary interleavings of `init` /
// `frob` / `fold`. This is a nonlinear multi-variable algebraic identity:
// `frob(dart)` adds `dart * rate` to debt, `fold(delta)` mutates `rate` and
// adds `Art * delta` to debt.
//
// Currently `#[ignore]`: this is a nonlinear invariant proof over symbolic
// products. The hard-arithmetic fallback can find concrete counterexamples,
// but it cannot certify that every path is safe. Re-enable when nonlinear
// invariant proofs are supported.
#[forgetest_init]
#[ignore = "engine gap: nonlinear bv-mul (Art * rate, symbolic*symbolic) returns solver unknown"]
fn minivat_fundamental_equation_parity(prj: _, cmd: _) {
    prj.add_test(
        "MiniVatFundamental.t.sol",
        r#"
import "forge-std/Test.sol";

contract MiniVat {
    uint256 public Art;
    uint256 public rate;
    uint256 public debt;

    function init() public {
        require(rate == 0, "rate not zero");
        rate = 10**27;
    }

    function frob(uint128 dart) public {
        unchecked {
            Art += dart;
            debt += uint256(dart) * rate;
        }
    }

    function fold(uint128 delta) public {
        unchecked {
            rate += delta;
            debt += Art * uint256(delta);
        }
    }
}

contract MiniVatFundamental is Test {
    MiniVat vat;

    function setUp() public {
        vat = new MiniVat();
        targetContract(address(vat));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.symbolic.width = 2048
    function invariant_dai() public view {
        assertEq(vat.debt(), vat.Art() * vat.rate(), "Fundamental Equation of DAI");
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_test("invariant_dai"))).failure();
}
