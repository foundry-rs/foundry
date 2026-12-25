use alloy_dyn_abi::{DynSolType, DynSolValue};
use alloy_primitives::U256;
use proptest::{
    prelude::Rng,
    strategy::{NewTree, Strategy, ValueTree},
    test_runner::TestRunner,
};

/// Value tree for unsigned ints (up to uint256).
pub struct UintValueTree {
    /// Lower base
    lo: U256,
    /// Current value
    curr: U256,
    /// Higher base
    hi: U256,
    /// If true cannot be simplified or complexified
    fixed: bool,
}

impl UintValueTree {
    /// Create a new tree
    /// # Arguments
    /// * `start` - Starting value for the tree
    /// * `fixed` - If `true` the tree would only contain one element and won't be simplified.
    const fn new(start: U256, fixed: bool) -> Self {
        Self { lo: U256::ZERO, curr: start, hi: start, fixed }
    }

    fn reposition(&mut self) -> bool {
        let interval = self.hi - self.lo;
        let new_mid = self.lo + interval / U256::from(2);

        if new_mid == self.curr {
            false
        } else {
            self.curr = new_mid;
            true
        }
    }
}

impl ValueTree for UintValueTree {
    type Value = U256;

    fn current(&self) -> Self::Value {
        self.curr
    }

    fn simplify(&mut self) -> bool {
        if self.fixed || (self.hi <= self.lo) {
            return false;
        }
        self.hi = self.curr;
        self.reposition()
    }

    fn complicate(&mut self) -> bool {
        if self.fixed || (self.hi <= self.lo) {
            return false;
        }

        self.lo = self.curr + U256::ONE;
        self.reposition()
    }
}

/// Value tree for unsigned ints (up to uint256).
/// The strategy combines 3 different strategies, each assigned a specific weight:
/// 1. Generate purely random value in a range. This will first choose bit size uniformly (up `bits`
///    param). Then generate a value for this bit size.
/// 2. Generate a random value around the edges (+/- 3 around 0 and max possible value)
/// 3. Generate a value from a predefined fixtures set
///
/// To define uint fixtures:
/// - return an array of possible values for a parameter named `amount` declare a function `function
///   fixture_amount() public returns (uint32[] memory)`.
/// - use `amount` named parameter in fuzzed test in order to include fixtures in fuzzed values
///   `function testFuzz_uint32(uint32 amount)`.
///
/// If fixture is not a valid uint type then error is raised and random value generated.
#[derive(Debug)]
pub struct UintStrategy {
    /// Bit size of uint (e.g. 256)
    bits: usize,
    /// A set of fixtures to be generated
    fixtures: Vec<DynSolValue>,
}

impl UintStrategy {
    /// Create a new strategy.
    /// #Arguments
    /// * `bits` - Size of uint in bits
    /// * `fixtures` - A set of fixed values to be generated (according to fixtures weight)
    pub fn new(bits: usize, fixtures: Option<&[DynSolValue]>) -> Self {
        Self { bits, fixtures: Vec::from(fixtures.unwrap_or_default()) }
    }

    fn generate_edge_tree(&self, runner: &mut TestRunner) -> NewTree<Self> {
        let rng = runner.rng();
        // Choose if we want values around 0 or max
        let is_min = rng.random::<bool>();
        let offset = U256::from(rng.random_range(0..4));
        let start = if is_min { offset } else { self.type_max().saturating_sub(offset) };
        Ok(UintValueTree::new(start, false))
    }

    fn generate_fixtures_tree(&self, runner: &mut TestRunner) -> NewTree<Self> {
        let fixture = random_fixture(&self.fixtures, runner, DynSolType::Uint(self.bits), |f| {
            f.as_uint().filter(|f| f.1 == self.bits)
        });
        match fixture {
            Some((start, _)) => Ok(UintValueTree::new(start, false)),
            None => self.generate_random_tree(runner),
        }
    }

    fn generate_random_tree(&self, runner: &mut TestRunner) -> NewTree<Self> {
        let rng = runner.rng();
        // generate random number of bits uniformly
        let bits = rng.random_range(0..=self.bits);
        Ok(UintValueTree::new(random_bits(rng, bits), false))
    }

    fn type_max(&self) -> U256 {
        if self.bits < 256 { (U256::ONE << self.bits) - U256::ONE } else { U256::MAX }
    }
}

impl Strategy for UintStrategy {
    type Tree = UintValueTree;
    type Value = U256;
    fn new_tree(&self, runner: &mut TestRunner) -> NewTree<Self> {
        // Edge cases weigh 10%, fixtures 40% and purely random values 50%.
        match runner.rng().random_range(0..100usize) {
            0..10 => self.generate_edge_tree(runner),
            10..50 => self.generate_fixtures_tree(runner),
            _ => self.generate_random_tree(runner),
        }
    }
}

/// Returns a random fixture that `valid` accepts. Returns `None` without fixtures, and logs an
/// error for a fixture that is not a valid `ty`.
pub(super) fn random_fixture<T>(
    fixtures: &[DynSolValue],
    runner: &mut TestRunner,
    ty: DynSolType,
    valid: impl FnOnce(&DynSolValue) -> Option<T>,
) -> Option<T> {
    if fixtures.is_empty() {
        return None;
    }
    let fixture = &fixtures[runner.rng().random_range(0..fixtures.len())];
    let value = valid(fixture);
    if value.is_none() {
        error!("{:?} is not a valid {} fixture", fixture, ty);
    }
    value
}

/// Returns a random value of at most `bits` bits.
pub(super) fn random_bits(rng: &mut impl Rng, bits: usize) -> U256 {
    // init 2 128-bit randoms
    let mut higher: u128 = rng.random_range(0..=u128::MAX);
    let mut lower: u128 = rng.random_range(0..=u128::MAX);

    // cut 2 randoms according to bits size
    match bits {
        x if x < 128 => {
            lower &= (1u128 << x) - 1;
            higher = 0;
        }
        x if (128..256).contains(&x) => higher &= (1u128 << (x - 128)) - 1,
        _ => {}
    };

    (U256::from(higher) << 128) | U256::from(lower)
}

#[cfg(test)]
mod tests {
    use crate::strategies::uint::UintValueTree;
    use alloy_primitives::U256;
    use proptest::strategy::ValueTree;

    #[test]
    fn test_uint_tree_complicate_max() {
        let mut uint_tree = UintValueTree::new(U256::MAX, false);
        assert_eq!(uint_tree.hi, U256::MAX);
        assert_eq!(uint_tree.curr, U256::MAX);
        uint_tree.complicate();
        assert_eq!(uint_tree.lo, U256::MIN);
    }
}
