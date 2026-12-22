use alloy_primitives::{U256, keccak256, uint};
use solar::{
    ast::ElementaryType,
    sema::{
        Gcx,
        builtins::Builtin,
        eval::ConstValue,
        hir::{Expr, ExprKind},
        ty::TyKind,
    },
};

const CHEATCODE_ADDRESS: U256 = uint!(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D_U256);

/// True if `expr` is a constant equal to the address of the cheatcode contract.
pub fn is_cheatcode_address(gcx: Gcx<'_>, expr: &Expr<'_>) -> bool {
    constant_word(gcx, expr, 0) == Some(CHEATCODE_ADDRESS)
}

/// The width of an elementary or contract cast that keeps the low-order bits in place.
pub fn cast_bits(gcx: Gcx<'_>, callee: &Expr<'_>) -> Option<usize> {
    let TyKind::Type(ty) = gcx.type_of_expr(callee.id)?.kind else { return None };
    match ty.kind {
        TyKind::Contract(_) | TyKind::Elementary(ElementaryType::Address(_)) => Some(160),
        TyKind::Elementary(ElementaryType::UInt(size) | ElementaryType::Int(size)) => {
            Some(size.bits() as usize)
        }
        // A bytesN cast can change alignment. Only bytes32 preserves the complete word.
        TyKind::Elementary(ElementaryType::FixedBytes(size)) if size.bits() == 256 => Some(256),
        _ => None,
    }
}

/// Evaluates the constant-address forms used by cheatcode declarations.
fn constant_word(gcx: Gcx<'_>, expr: &Expr<'_>, depth: usize) -> Option<U256> {
    if depth >= 16 {
        return None;
    }
    let expr = expr.peel_parens();
    if let Ok(value) = gcx.const_eval().eval_expr(expr) {
        return value.as_word();
    }
    if let Some(id) = gcx.resolved_variable(expr) {
        let var = gcx.hir.variable(id);
        return var
            .is_constant()
            .then_some(var.initializer)
            .flatten()
            .and_then(|init| constant_word(gcx, init, depth + 1));
    }
    match &expr.kind {
        ExprKind::Call(callee, args)
            if callee.split_call_options().1.is_none() && args.exprs().count() == 1 =>
        {
            let arg = args.exprs().next()?;
            if gcx.resolved_builtin(callee) == Some(Builtin::Keccak256) {
                let ConstValue::Bytes(bytes, _) = gcx.const_eval().eval_expr(arg).ok()? else {
                    return None;
                };
                return Some(keccak256(bytes.as_byte_str()).into());
            }
            let bits = cast_bits(gcx, callee)?;
            let value = constant_word(gcx, arg, depth + 1)?;
            Some(value & (U256::MAX >> (256 - bits)))
        }
        ExprKind::Payable(inner) => constant_word(gcx, inner, depth + 1),
        _ => None,
    }
}
