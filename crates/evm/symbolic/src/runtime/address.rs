use super::*;

/// Start of the addresses that [`SymExpr::representative_symbolic_address`] returns.
const REPRESENTATIVE_PREFIX: [u8; 4] = [0xfe, 0x8d, 0x3a, 0xc5];

impl SymExpr {
    /// Returns the address of the account that holds the state of this symbolic address.
    pub(crate) fn representative_symbolic_address(&self) -> Address {
        let digest = keccak256(self.symbolic_address_key());
        let mut address = Address::ZERO;
        let (prefix, rest) = address.split_at_mut(REPRESENTATIVE_PREFIX.len());
        prefix.copy_from_slice(&REPRESENTATIVE_PREFIX);
        rest.copy_from_slice(&digest[..rest.len()]);
        address
    }

    pub(crate) fn symbolic_address_key(&self) -> String {
        if let Some(value) = self.as_const() {
            format!("concrete-address:{:?}", word_to_address(value))
        } else {
            let expr = self.symbolic_address_canonical();
            let identity = expr.address_byte_terms_for_equivalence().map_or_else(
                || ExpressionDigests::identity([expr]),
                |bytes| ExpressionDigests::identity(&bytes),
            );
            format!("symbolic-address:{identity:?}")
        }
    }

    /// Keeps the low 160 bits of a word, as the EVM reads an address operand.
    pub(crate) fn address_operand(self, cx: &mut SymCx) -> Self {
        let mask = Self::constant(cx, (U256::ONE << 160) - U256::ONE);
        Self::binop(cx, SymBinOp::And, self, mask)
    }

    pub(crate) fn address_match_condition(&self, cx: &mut SymCx, address: Address) -> SymBoolExpr {
        if let Some(word) = self.as_const() {
            return SymBoolExpr::constant(cx, word == address_word(address));
        }
        let Some(terms) =
            (12..32).map(|index| self.byte_term(cx, index)).collect::<Option<Vec<_>>>()
        else {
            let address = Self::constant(cx, address_word(address));
            return SymBoolExpr::eq(cx, self.clone(), address);
        };
        let conditions = terms
            .into_iter()
            .zip(address.as_slice())
            .map(|(term, &byte)| {
                let byte = Self::constant(cx, U256::from(byte));
                SymBoolExpr::eq(cx, term, byte)
            })
            .collect();
        SymBoolExpr::and(cx, conditions)
    }

    /// Returns the condition under which this word and `other` name the same address.
    pub(crate) fn same_address_condition(&self, cx: &mut SymCx, other: &Self) -> SymBoolExpr {
        let [left, right] = [self, other].map(|word| word.clone().address_operand(cx));
        SymBoolExpr::eq(cx, left, right)
    }

    pub(crate) fn symbolic_address_equivalent(&self, alias: &Self) -> bool {
        match (self.as_const(), alias.as_const()) {
            (Some(left), Some(right)) => word_to_address(left) == word_to_address(right),
            (None, None) => {
                let this = self.symbolic_address_canonical();
                let alias = alias.symbolic_address_canonical();
                this == alias
                    || this
                        .address_byte_terms_for_equivalence()
                        .zip(alias.address_byte_terms_for_equivalence())
                        .is_some_and(|(this, alias)| this == alias)
            }
            _ => false,
        }
    }

    fn symbolic_address_canonical(&self) -> &Self {
        match self.kind() {
            SymExprKind::BinOp(SymBinOp::And, left, right) if right.is_address_mask() => {
                left.symbolic_address_canonical()
            }
            _ => self,
        }
    }

    fn address_byte_terms_for_equivalence(&self) -> Option<Vec<Self>> {
        (12..32).map(|index| self.extracted_byte_source(index)).collect()
    }

    fn is_address_mask(&self) -> bool {
        self.as_const() == Some((U256::ONE << 160) - U256::ONE)
    }

    /// Returns the Keccak hash whose low 160 bits this word keeps, as a CREATE2 address does.
    pub(crate) fn address_keccak(&self) -> Option<&Self> {
        match self.kind() {
            SymExprKind::BinOp(SymBinOp::And, left, right)
                if right.is_address_mask() && matches!(left.kind(), SymExprKind::Keccak { .. }) =>
            {
                Some(left)
            }
            _ => None,
        }
    }
}

pub(crate) fn mask_bits(value: U256, bits: usize) -> U256 {
    if bits >= 256 { value } else { value & ((U256::ONE << bits) - U256::ONE) }
}

pub(crate) fn address_word(address: Address) -> U256 {
    address.into_word().into()
}

pub(crate) fn word_to_address(value: U256) -> Address {
    Address::from_word(value.into())
}

/// Returns whether `address` is one that holds the state of a symbolic address.
pub(crate) fn is_representative(address: Address) -> bool {
    address.starts_with(&REPRESENTATIVE_PREFIX)
}

/// Fails if `address`, which the program names itself, is one that holds the state of a symbolic
/// address. The program means another account there.
pub(crate) fn ensure_no_representative(address: Address) -> Result<(), SymbolicError> {
    if is_representative(address) {
        return Err(SymbolicError::Unsupported("address reserved for symbolic accounts"));
    }
    Ok(())
}

/// Returns the symbol that `input` identifies among those with this `prefix`. It carries the whole
/// digest, since two inputs with one symbol would always have the same value.
pub(crate) fn stable_symbol(cx: &mut SymCx, prefix: &'static str, input: &[u8]) -> Symbol {
    cx.intern(&format!("{prefix}_{:x}", keccak256(input)))
}
