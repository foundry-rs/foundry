use super::*;
use inturn::InternerSymbol;
use std::num::NonZeroU32;

pub(crate) type SymbolicVars = IndexSet<Symbol>;

/// Concrete SMT array assignment mapping 256-bit indices to values with a default fallback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SymbolicArrayModel {
    pub(crate) default: U256,
    pub(crate) entries: HashMap<U256, U256>,
}

impl SymbolicArrayModel {
    pub(crate) fn get(&self, index: U256) -> U256 {
        self.entries.get(&index).copied().unwrap_or(self.default)
    }
}

/// Concrete assignment of word and array symbols extracted from a solver model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SymbolicModel {
    words: HashMap<Symbol, U256>,
    arrays: HashMap<Symbol, SymbolicArrayModel>,
}

impl SymbolicModel {
    pub(crate) fn insert_array(&mut self, name: Symbol, array: SymbolicArrayModel) {
        self.arrays.insert(name, array);
    }

    pub(crate) fn merge_model(&mut self, other: Self) {
        self.words.extend(other.words);
        self.arrays.extend(other.arrays);
    }

    pub(crate) fn extend_from_model(&mut self, other: &Self) {
        self.words.extend(other.words.iter().map(|(&k, &v)| (k, v)));
        for (&name, array) in &other.arrays {
            self.arrays.insert(name, array.clone());
        }
    }
}

impl Deref for SymbolicModel {
    type Target = HashMap<Symbol, U256>;

    fn deref(&self) -> &Self::Target {
        &self.words
    }
}

impl DerefMut for SymbolicModel {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.words
    }
}

impl FromIterator<(Symbol, U256)> for SymbolicModel {
    fn from_iter<T: IntoIterator<Item = (Symbol, U256)>>(iter: T) -> Self {
        Self { words: iter.into_iter().collect(), arrays: HashMap::default() }
    }
}

pub(crate) trait SymbolicModelLookup {
    fn value(&self, name: Symbol) -> Option<U256>;

    fn array_value(&self, _name: Symbol, _index: U256) -> Option<U256> {
        None
    }

    fn contains_array(&self, _name: Symbol) -> bool {
        false
    }

    fn contains_name(&self, name: Symbol) -> bool {
        self.value(name).is_some()
    }
}

impl SymbolicModelLookup for SymbolicModel {
    fn value(&self, name: Symbol) -> Option<U256> {
        self.words.get(&name).copied()
    }

    fn array_value(&self, name: Symbol, index: U256) -> Option<U256> {
        self.arrays.get(&name).map(|array| array.get(index))
    }

    fn contains_array(&self, name: Symbol) -> bool {
        self.arrays.contains_key(&name)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Symbol(NonZeroU32);

impl Symbol {
    pub(crate) const fn from_raw(id: NonZeroU32) -> Self {
        Self(id)
    }

    pub(crate) const fn id(&self) -> NonZeroU32 {
        self.0
    }
}

impl InternerSymbol for Symbol {
    fn try_from_usize(id: usize) -> Option<Self> {
        id.checked_add(1).and_then(|id| u32::try_from(id).ok()).and_then(NonZeroU32::new).map(Self)
    }

    fn to_usize(self) -> usize {
        usize::try_from(self.0.get() - 1).expect("symbol id fits usize")
    }
}

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sym{}", self.id())
    }
}
