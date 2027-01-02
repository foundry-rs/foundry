#![allow(clippy::too_many_arguments)]
use crate::{
    FormatterConfig, InlineConfig,
    pp::{self, BreakToken, SIZE_INFINITY, Token},
    state::sol::BinOpGroup,
};
use foundry_common::{
    comments::{Comment, CommentStyle, Comments, estimate_line_width, line_with_tabs},
    iter::IterDelimited,
};
use foundry_config::fmt::{DocCommentStyle, IndentStyle, IntTypes};
use solar::parse::{
    ast::{self, Span, Visit},
    interface::{BytePos, SpannedOption, data_structures::Never, source_map::SourceFile},
    token,
};
use std::{
    borrow::Cow,
    ops::{ControlFlow, Deref},
    sync::Arc,
};

mod common;
mod sol;
mod yul;

/// Specifies the nature of a complex call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CallContextKind {
    /// A chained method call, `a().b()`.
    Chained,

    /// A nested function call, `a(b())`.
    Nested,
}

/// Formatting context for a call expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CallContext {
    /// The kind call.
    pub(super) kind: CallContextKind,

    /// The size of the callee's head, excluding its arguments.
    pub(super) size: usize,

    /// Whether this chain context added its own indentation box.
    pub(super) has_indent: bool,
}

impl CallContext {
    pub(super) const fn nested(size: usize) -> Self {
        Self { kind: CallContextKind::Nested, size, has_indent: false }
    }

    pub(super) const fn chained(size: usize, has_indent: bool) -> Self {
        Self { kind: CallContextKind::Chained, size, has_indent }
    }

    pub(super) const fn is_nested(&self) -> bool {
        matches!(self.kind, CallContextKind::Nested)
    }

    pub(super) const fn is_chained(&self) -> bool {
        matches!(self.kind, CallContextKind::Chained)
    }
}

#[derive(Debug, Default)]
pub(super) struct CallStack {
    stack: Vec<CallContext>,
}

impl Deref for CallStack {
    type Target = [CallContext];
    fn deref(&self) -> &Self::Target {
        &self.stack
    }
}

impl CallStack {
    pub(crate) fn push(&mut self, call: CallContext) {
        self.stack.push(call);
    }

    pub(crate) fn pop(&mut self) -> Option<CallContext> {
        self.stack.pop()
    }

    pub(crate) fn is_nested(&self) -> bool {
        self.last().is_some_and(|call| call.is_nested())
    }

    /// Returns true if the direct parent chain has its own indentation.
    /// Used to determine if commasep should skip its own indentation (to avoid double indent).
    pub(crate) const fn has_indented_parent_chain(&self) -> bool {
        matches!(
            self.stack.as_slice(),
            [.., parent, last] if last.is_nested() && parent.is_chained() && parent.has_indent
        )
    }
}

#[derive(Clone, Copy)]
struct ChainedNamedCall {
    callee: Span,
    keep_inline: bool,
}

pub(super) struct State<'sess, 'ast> {
    // CORE COMPONENTS
    pub(super) s: pp::Printer,
    ind: isize,

    file: &'sess SourceFile,
    pub(super) comments: Comments,
    config: Arc<FormatterConfig>,
    inline_config: InlineConfig<()>,
    cursor: SourcePos,
    /// Contiguous line doc groups whose directives require preserving their style and line breaks.
    directive_doc_groups: Vec<Span>,
    /// Source range copied verbatim by the latest run of contiguous `print_span` calls.
    copied: Option<Span>,
    /// Positions in expressions where the printed width differs from the source, with the width
    /// that printing adds, in source order. See [`ExprWidthDeltas`].
    expr_width_deltas: Vec<(BytePos, isize)>,

    // FORMATTING CONTEXT:
    // Whether the source file uses CRLF (`\r\n`) line endings.
    has_crlf: bool,
    // The current contract being formatted, if inside a contract definition.
    contract: Option<&'ast ast::ItemContract<'ast>>,
    // Current block nesting depth (incremented for each `{...}` block entered).
    block_depth: usize,
    // Stack tracking nested and chained function calls.
    call_stack: CallStack,

    // Whether the current statement should be formatted as a single line, or not.
    single_line_stmt: Option<bool>,
    // The current binary expression chain context, if inside one.
    binary_expr: Option<BinOpGroup>,
    // Whether inside a `return` statement that contains a binary expression, or not.
    return_bin_expr: bool,
    // Whether inside a call with call options and at least one argument.
    call_with_opts_and_args: bool,
    // Callee of the current chained call with named arguments, if any.
    chained_named_call: Option<ChainedNamedCall>,
    // Whether to skip the index soft breaks because the callee fits inline.
    skip_index_break: bool,
    // Whether inside an `emit` or `revert` call with a qualified path, or not.
    emit_or_revert: bool,
    // Whether inside a variable initialization expression, or not.
    var_init: bool,
    // Whether assignments belong to a certified inline body or a normalized sizing probe.
    inline_assignments: bool,
}

impl std::ops::Deref for State<'_, '_> {
    type Target = pp::Printer;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.s
    }
}

impl std::ops::DerefMut for State<'_, '_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.s
    }
}

struct SourcePos {
    pos: BytePos,
    enabled: bool,
}

impl SourcePos {
    /// While `enabled`, the position is a loose lower bound that is resynced by `advance_to`.
    /// While disabled, it is the exact start of the not-yet-printed source of a disabled region.
    pub(super) fn advance(&mut self, bytes: u32) {
        self.pos += BytePos(bytes);
    }

    pub(super) fn advance_to(&mut self, pos: BytePos, enabled: bool) {
        // Ignore stale updates while disabled, as the exact position must be preserved until the
        // remainder of the disabled region has been printed.
        if self.enabled || pos >= self.pos {
            self.pos = std::cmp::max(pos, self.pos);
            self.enabled = enabled;
        }
    }

    pub(super) fn next_line(&mut self, is_at_crlf: bool) {
        self.pos += if is_at_crlf { 2 } else { 1 };
    }

    pub(super) fn span(&self, to: BytePos) -> Span {
        Span::new(self.pos, to)
    }
}

pub(super) enum Separator {
    Nbsp,
    Space,
    Hardbreak,
    SpaceOrNbsp(bool),
}

impl Separator {
    fn print(&self, p: &mut pp::Printer) {
        match self {
            Self::Nbsp => p.nbsp(),
            Self::Space => p.space(),
            Self::Hardbreak => p.hardbreak(),
            Self::SpaceOrNbsp(breaks) => p.space_or_nbsp(*breaks),
        }
    }
}

/// Collects the integer types in expressions that the printer respells, and the spaces between
/// tokens that it adds or removes.
struct ExprWidthDeltas<'a, 'sess, 'ast> {
    state: &'a State<'sess, 'ast>,
    deltas: Vec<(BytePos, isize)>,
}

impl ExprWidthDeltas<'_, '_, '_> {
    /// Records the difference between the spaces from `lo` to `hi` and the printed ones.
    ///
    /// `printed` tells whether the printer puts a space there, and `at_break` whether the estimate
    /// counts one if the source has a line break there. It counts a run of spaces as one.
    ///
    /// The difference is recorded at `pos`. That is a position before `lo` if the next expression
    /// can start at `lo`, whose own width must not include it.
    fn spaces(&mut self, pos: BytePos, lo: BytePos, hi: BytePos, printed: bool, at_break: bool) {
        if lo > hi {
            return;
        }
        let span = Span::new(lo, hi);
        let Some(snip) = self.state.snippet(span) else { return };
        // Comments have their own spacing, and disabled code is printed as written.
        if !snip.trim().is_empty() || self.state.inline_config.is_disabled(span) {
            return;
        }
        let measured = if snip.contains('\n') { at_break } else { !snip.is_empty() };
        if printed != measured {
            self.deltas.push((pos, isize::from(printed) - isize::from(measured)));
        }
    }

    /// Records the spaces around the token from `lo` to `hi`, if there is one. `printed` tells
    /// whether the printer puts a space before and after it.
    fn around_token(&mut self, lo: BytePos, hi: BytePos, printed: (bool, bool)) {
        if lo > hi {
            return;
        }
        let Some(snip) = self.state.snippet(Span::new(lo, hi)) else { return };
        if snip.contains("/*") || snip.contains("//") {
            return;
        }
        let token = snip.trim();
        if token.is_empty() {
            return self.spaces(lo, lo, hi, printed.0 || printed.1, false);
        }
        // The estimate counts a space for a line break next to an operator, or after a comma.
        let is_operator = |c: char| "&|=><+-*/%^?:".contains(c);
        let before_at_break = token.starts_with(is_operator);
        let after_at_break = token.ends_with(is_operator) || token.ends_with(',');
        let token_lo = lo + (snip.len() - snip.trim_start().len()) as u32;
        self.spaces(lo, lo, token_lo, printed.0, before_at_break);
        self.spaces(lo, token_lo + token.len() as u32, hi, printed.1, after_at_break);
    }

    /// Records the spaces around the operator between two operands.
    fn operator(&mut self, lhs: Span, rhs: Span) {
        self.around_token(lhs.hi(), rhs.lo(), (true, true));
    }

    /// Records the spaces around the separator between two elements.
    fn separator(&mut self, prev: Span, next: Span) {
        self.around_token(prev.hi(), next.lo(), (false, true));
    }

    /// Records the spaces around a token, or between two, where the printer puts none.
    fn no_spaces(&mut self, lo: BytePos, hi: BytePos) {
        self.around_token(lo, hi, (false, false));
    }

    /// Records the spaces between the elements of a delimited list. Omitted tuple elements are not
    /// in `elements`, and only an element after a comma has a space before it.
    fn list(&mut self, list: Span, elements: impl Iterator<Item = Span>) {
        let mut pos = list.lo() + 1;
        for element in elements.map(Some).chain([None]) {
            let next = element.map_or(list.hi() - 1, |element| element.lo());
            let mut last_comma = None;
            while pos < next
                && let Some(comma) = self.state.find_uncommented_char(Span::new(pos, next), ',')
            {
                self.spaces(last_comma.unwrap_or(pos), pos, comma, false, last_comma.is_some());
                pos = comma + 1;
                last_comma = Some(comma);
            }
            let after_comma = last_comma.is_some();
            let printed = after_comma && element.is_some();
            self.spaces(last_comma.unwrap_or(pos), pos, next, printed, after_comma);
            pos = element.map_or(next, |element| element.hi());
        }
    }

    /// Records the spaces between `base` and the `open` delimiter after it, and returns the
    /// position of that delimiter.
    fn suffix(&mut self, base: Span, end: BytePos, open: char) -> Option<BytePos> {
        let open = self.state.find_uncommented_char(Span::new(base.hi(), end), open)?;
        self.no_spaces(base.hi(), open);
        Some(open)
    }

    fn int_type(&mut self, ty: &ast::Type<'_>) {
        let delta = self.state.int_type_delta(ty);
        if delta != 0 {
            self.deltas.push((ty.span.lo(), delta));
        }
    }
}

impl<'ast> Visit<'ast> for ExprWidthDeltas<'_, '_, '_> {
    type BreakValue = Never;

    fn visit_stmt(&mut self, stmt: &'ast ast::Stmt<'ast>) -> ControlFlow<Self::BreakValue> {
        if let ast::StmtKind::Emit(path, args) | ast::StmtKind::Revert(path, args) = &stmt.kind {
            self.no_spaces(path.span().hi(), args.span.lo());
        }
        self.walk_stmt(stmt)
    }

    fn visit_expr(&mut self, expr: &'ast ast::Expr<'ast>) -> ControlFlow<Self::BreakValue> {
        let span = expr.span;
        match &expr.kind {
            ast::ExprKind::New(ty) => {
                self.int_type(ty);
                self.spaces(span.lo(), span.lo() + "new".len() as u32, ty.span.lo(), true, false);
            }
            ast::ExprKind::Delete(expr) => {
                let lo = span.lo() + "delete".len() as u32;
                self.spaces(span.lo(), lo, expr.span.lo(), true, false);
            }
            ast::ExprKind::Type(ty) => self.int_type(ty),
            ast::ExprKind::TypeCall(ty) => {
                self.int_type(ty);
                self.no_spaces(span.lo() + "type".len() as u32, ty.span.lo());
                self.no_spaces(ty.span.hi(), span.hi());
            }
            ast::ExprKind::Binary(lhs, op, rhs)
                if self.state.config.pow_no_space && matches!(op.kind, ast::BinOpKind::Pow) =>
            {
                self.no_spaces(lhs.span.hi(), rhs.span.lo());
            }
            ast::ExprKind::Binary(lhs, _, rhs) | ast::ExprKind::Assign(lhs, _, rhs) => {
                self.operator(lhs.span, rhs.span);
            }
            ast::ExprKind::Ternary(cond, then, els) => {
                self.operator(cond.span, then.span);
                self.operator(then.span, els.span);
            }
            ast::ExprKind::Unary(op, operand) => {
                if op.kind.is_prefix() {
                    self.no_spaces(op.span.lo(), operand.span.lo());
                } else {
                    self.no_spaces(operand.span.hi(), op.span.hi());
                }
            }
            ast::ExprKind::Member(base, member) => {
                self.no_spaces(base.span.hi(), member.span.lo());
            }
            ast::ExprKind::Call(callee, args) => {
                self.no_spaces(callee.span.hi(), args.span.lo());
            }
            ast::ExprKind::CallOptions(callee, _) => {
                self.suffix(callee.span, span.hi(), '{');
            }
            ast::ExprKind::Payable(args) => {
                self.no_spaces(span.lo() + "payable".len() as u32, args.span.lo());
            }
            ast::ExprKind::Index(base, kind) => {
                if let Some(open) = self.suffix(base.span, span.hi(), '[') {
                    let index = Span::new(open, span.hi());
                    match kind {
                        ast::IndexKind::Index(expr) => {
                            self.list(index, expr.iter().map(|expr| expr.span));
                        }
                        ast::IndexKind::Range(start, end) => {
                            let start = start.as_ref().map(|expr| expr.span);
                            let end = end.as_ref().map(|expr| expr.span);
                            let (lo, hi) = (index.lo() + 1, index.hi() - 1);
                            if let Some(start) = start {
                                self.no_spaces(lo, start.lo());
                            }
                            // The colon.
                            self.no_spaces(
                                start.map_or(lo, |start| start.hi()),
                                end.map_or(hi, |end| end.lo()),
                            );
                            if let Some(end) = end {
                                self.no_spaces(end.hi(), hi);
                            }
                        }
                    }
                }
            }
            ast::ExprKind::Array(exprs) => self.list(span, exprs.iter().map(|expr| expr.span)),
            ast::ExprKind::Tuple(exprs) => {
                self.list(
                    span,
                    exprs.iter().filter_map(|expr| match expr {
                        SpannedOption::Some(expr) => Some(expr.span),
                        SpannedOption::None(_) => None,
                    }),
                );
            }
            _ => {}
        }
        self.walk_expr(expr)
    }

    fn visit_call_args(
        &mut self,
        args: &'ast ast::CallArgs<'ast>,
    ) -> ControlFlow<Self::BreakValue> {
        let span = args.span;
        match &args.kind {
            // The span is empty if there is no list, as in a modifier without arguments.
            _ if span.lo() == span.hi() => {}
            ast::CallArgsKind::Unnamed(exprs) => {
                self.list(span, exprs.iter().map(|expr| expr.span));
            }
            ast::CallArgsKind::Named(args) => {
                // Between the parentheses and the braces.
                let after = args.last().map_or(span.lo(), |arg| arg.value.span.hi());
                let open = self.state.find_uncommented_char(span, '{');
                let close = self.state.find_uncommented_char(Span::new(after, span.hi()), '}');
                if let (Some(open), Some(close)) = (open, close) {
                    self.no_spaces(span.lo() + 1, open);
                    self.no_spaces(close + 1, span.hi() - 1);
                }
            }
        }
        self.walk_call_args(args)
    }

    fn visit_named_args(
        &mut self,
        args: &'ast ast::NamedArgList<'ast>,
    ) -> ControlFlow<Self::BreakValue> {
        for arg in args.iter() {
            self.separator(arg.name.span, arg.value.span);
        }
        for pair in args.windows(2) {
            self.separator(pair[0].value.span, pair[1].name.span);
        }
        self.walk_named_args(args)
    }
}

/// Generic methods
impl<'sess> State<'sess, '_> {
    pub(super) fn new(
        file: &'sess SourceFile,
        config: Arc<FormatterConfig>,
        inline_config: InlineConfig<()>,
        comments: Comments,
    ) -> Self {
        let directive_doc_groups = Self::directive_doc_groups(file, &comments);
        Self {
            s: pp::Printer::new(
                config.line_length,
                matches!(config.style, IndentStyle::Tab).then(|| config.tab_width),
            ),
            ind: config.tab_width as isize,
            file,
            comments,
            config,
            inline_config,
            cursor: SourcePos { pos: file.start_pos, enabled: true },
            directive_doc_groups,
            copied: None,
            expr_width_deltas: Vec::new(),
            has_crlf: false,
            contract: None,
            single_line_stmt: None,
            call_with_opts_and_args: false,
            chained_named_call: None,
            skip_index_break: false,
            binary_expr: None,
            return_bin_expr: false,
            emit_or_revert: false,
            var_init: false,
            inline_assignments: false,
            block_depth: 0,
            call_stack: CallStack::default(),
        }
    }

    /// Checks a span of the source for a carriage return (`\r`) to determine if the file
    /// uses CRLF line endings.
    ///
    /// If a `\r` is found, `self.has_crlf` is set to `true`. This is intended to be
    /// called once at the beginning of the formatting process for efficiency.
    fn check_crlf(&mut self, span: Span) {
        if let Some(snip) = self.snippet(span)
            && snip.contains('\r')
        {
            self.has_crlf = true;
        }
    }

    /// Checks if the cursor is currently positioned at the start of a CRLF sequence (`\r\n`).
    /// The check is only meaningful if `self.has_crlf` is true.
    fn is_at_crlf(&self) -> bool {
        self.has_crlf && self.char_at(self.cursor.pos) == Some('\r')
    }

    /// Advances the cursor past the line break assumed to be represented by a printed separator.
    ///
    /// While the cursor is disabled it marks the exact start of not-yet-printed source, so it may
    /// only advance if it actually sits at a line break; otherwise the separator does not consume
    /// any source (e.g. it was already printed verbatim by a disabled trailing comment).
    fn cursor_next_line(&mut self) {
        if self.cursor.enabled || matches!(self.char_at(self.cursor.pos), Some('\n' | '\r')) {
            self.cursor.next_line(self.is_at_crlf());
        }
    }

    /// Computes the space left, bounded by the max space left.
    fn space_left(&self) -> usize {
        std::cmp::min(self.s.space_left(), self.max_space_left(0))
    }

    /// Computes the maximum space left given the context information available:
    /// `block_depth`, `tab_width`, and a user-defined unavailable size `prefix_len`.
    fn max_space_left(&self, prefix_len: usize) -> usize {
        self.config
            .line_length
            .saturating_sub(self.block_depth * self.config.tab_width + prefix_len)
    }

    fn break_offset_if_not_bol(&mut self, n: usize, off: isize, search: bool) {
        // When searching, the break token is expected to be inside a closed box. Thus, we will
        // traverse the buffer and evaluate the first non-end token.
        if search {
            // We do something pretty sketchy here: tuck the nonzero offset-adjustment we
            // were going to deposit along with the break into the previous hardbreak.
            self.find_and_replace_last_token_still_buffered(
                pp::Printer::hardbreak_tok_offset(off),
                |token| token.is_hardbreak(),
            );
            return;
        }

        // When not explicitly searching, the break token is expected to be the last token.
        if !self.is_beginning_of_line() {
            self.break_offset(n, off)
        } else if off != 0
            && let Some(last_token) = self.last_token_still_buffered()
            && last_token.is_hardbreak()
        {
            // We do something pretty sketchy here: tuck the nonzero offset-adjustment we
            // were going to deposit along with the break into the previous hardbreak.
            self.replace_last_token_still_buffered(pp::Printer::hardbreak_tok_offset(off));
        }
    }

    fn braces_break(&mut self) {
        if self.config.bracket_spacing {
            self.space();
        } else {
            self.zerobreak();
        }
    }
}

/// Span to source.
impl<'sess> State<'sess, '_> {
    fn snippet(&self, span: Span) -> Option<&'sess str> {
        let start = span.lo().0.checked_sub(self.file.start_pos.0)? as usize;
        let end = span.hi().0.checked_sub(self.file.start_pos.0)? as usize;
        self.file.src.get(start..end)
    }

    fn source_line(&self, pos: BytePos) -> usize {
        self.file.lookup_line(self.file.relative_position(pos)).map_or(0, |line| line + 1)
    }

    fn char_at(&self, pos: BytePos) -> Option<char> {
        let offset = pos.0.checked_sub(self.file.start_pos.0)? as usize;
        self.file.src.get(offset..)?.chars().next()
    }

    /// Returns whether only whitespace precedes the span on its first line, and only whitespace
    /// or a line comment follows it on its last line.
    fn has_no_code_on_its_lines(&self, span: Span) -> bool {
        let Some(lo) = span.lo().0.checked_sub(self.file.start_pos.0) else { return false };
        let before = &self.file.src[..lo as usize];
        before[before.rfind('\n').map_or(0, |i| i + 1)..].trim().is_empty()
            && !self.has_code_after_on_its_line(span)
    }

    /// Returns whether the comment is a non-empty block doc comment that `docs_style = "line"`
    /// prints as `///` unless it is kept beside code.
    fn is_line_style_block_doc(&self, cmnt: &Comment) -> bool {
        self.config.docs_style == DocCommentStyle::Line
            && cmnt.is_doc
            && cmnt.kind == ast::CommentKind::Block
            && cmnt.lines.len() > 2
            && !self.preserve_doc_comment(cmnt)
    }

    /// Returns whether a line style block doc comment after code stays a block. A single-line one
    /// or one with code after it stays beside that code, and so does a trailing one, as that is
    /// what a kept mixed one becomes when a line break follows it. A multi-line mixed one followed
    /// only by a line comment is printed as `///` and ends its line.
    fn keeps_line_style_block_doc(&self, cmnt: &Comment) -> bool {
        self.is_line_style_block_doc(cmnt)
            && (cmnt.style.is_trailing()
                || cmnt.style.is_mixed()
                    && (cmnt.lines.len() == 3 || self.has_code_after_on_its_line(cmnt.span)))
    }

    /// Returns whether anything but whitespace or a line comment follows the span on its last line.
    fn has_code_after_on_its_line(&self, span: Span) -> bool {
        let Some(hi) = span.hi().0.checked_sub(self.file.start_pos.0) else { return true };
        let after = &self.file.src[hi as usize..];
        let after = after[..after.find('\n').unwrap_or(after.len())].trim();
        !after.is_empty() && !after.starts_with("//")
    }

    /// Returns the position of the first `{` within the span, ignoring the ones inside comments.
    fn find_opening_brace(&self, span: Span) -> Option<BytePos> {
        self.find_uncommented_char(span, '{')
    }

    /// Returns the position of the first matching character within the span, ignoring comments.
    fn find_uncommented_char(&self, span: Span, needle: char) -> Option<BytePos> {
        let snip = self.snippet(span)?;
        let mut idx = 0;
        while idx < snip.len() {
            let rest = &snip[idx..];
            if rest.starts_with(needle) {
                return Some(span.lo() + idx as u32);
            }
            idx += if let Some(line) = rest.strip_prefix("//") {
                2 + line.find('\n').unwrap_or(line.len())
            } else if let Some(block) = rest.strip_prefix("/*") {
                2 + block.find("*/").map_or(block.len(), |end| end + 2)
            } else {
                rest.chars().next().map_or(1, char::len_utf8)
            };
        }
        None
    }

    fn print_span(&mut self, span: Span) {
        match self.snippet(span) {
            Some(s) => self.s.word(if matches!(self.config.style, IndentStyle::Tab) {
                snippet_with_tabs(s, self.config.tab_width)
            } else {
                s.to_owned()
            }),
            None => panic!("failed to print {span:?}: invalid source span"),
        }
        self.copied = Some(match self.copied {
            Some(copied) if (copied.lo()..=copied.hi()).contains(&span.lo()) => copied.to(span),
            _ => span,
        });
        // Drop comments that are included in the span.
        while let Some(cmnt) = self.peek_comment() {
            if cmnt.pos() >= span.hi() {
                break;
            }
            let _ = self.next_comment().unwrap();
        }
        // Update cursor
        self.cursor.advance_to(span.hi(), false);
    }

    /// Returns `true` if the span is disabled and has been printed as-is.
    #[must_use]
    fn handle_span(&mut self, span: Span, skip_prev_cmnts: bool) -> bool {
        if !skip_prev_cmnts {
            self.print_comments(span.lo(), CommentConfig::default());
        }
        self.print_span_if_disabled(span)
    }

    /// Returns `true` if the span is disabled and has been printed as-is.
    #[inline]
    #[must_use]
    fn print_span_if_disabled(&mut self, span: Span) -> bool {
        // A previous verbatim copy may already include this span, such as a `disable-line`
        // comment copied from right after the first item on its line. The cursor alone cannot
        // tell, because it also skips source that was never printed.
        if self.inline_config.is_disabled(span) && self.copied.is_some_and(|c| c.contains(span)) {
            return true;
        }
        let mut cursor_span = self.cursor.span(span.hi());
        if self.inline_config.is_disabled(cursor_span) {
            // A hardbreak indents the line that the copy starts. Skip the source indent before the
            // span, or each run adds it to the printed one. A line break is not part of the indent:
            // it is a blank line of the source and stays.
            if self.is_bol_after_hardbreak()
                && let Some(snip) = self.snippet(cursor_span)
            {
                let ws_len = snip.len() - snip.trim_start_matches([' ', '\t']).len();
                cursor_span = cursor_span.with_lo(cursor_span.lo() + BytePos(ws_len as u32));
            }
            self.print_span_cold(cursor_span);
            return true;
        }
        if self.inline_config.is_disabled(span) {
            self.print_span_cold(span);
            return true;
        }
        false
    }

    #[cold]
    fn print_span_cold(&mut self, span: Span) {
        self.print_span(span);
    }

    fn print_tokens(&mut self, tokens: &[token::Token]) {
        // Leave unchanged.
        let span = Span::join_first_last(tokens.iter().map(|t| t.span));
        self.print_span(span);
    }

    fn print_word(&mut self, w: impl Into<Cow<'static, str>>) {
        let cow = w.into();
        self.cursor.advance(cow.len() as u32);
        self.word(cow);
    }

    /// Prints a word that the printer spells itself, such as a keyword or an operator, whose
    /// source token starts at `pos`.
    ///
    /// A disabled span is copied from the cursor, so the cursor must move past the token first,
    /// or the copy prints it again. The printer's separators stand for the source between the
    /// cursor and the token, except on a line started by a verbatim copy, which gets no indent:
    /// its disabled source indent is copied instead. A trailing space in `w` stands for one source
    /// space or tab after the token, if there is one, so `w` may also be a lone space after a token
    /// that ends at `pos`, or empty before a token that the caller prints. A token that a verbatim
    /// copy already printed is skipped.
    fn print_word_at(&mut self, pos: BytePos, mut w: &'static str) {
        let token = Span::new(pos, pos + BytePos(w.trim().len() as u32));
        if !self.cursor.enabled && self.copied.is_some_and(|c| c.contains(token)) {
            return;
        }
        if self.cursor.pos < pos
            && self.is_bol_after_verbatim_break()
            && self.print_span_if_disabled(self.cursor.span(pos))
        {
            w = w.trim_start();
        }
        let hi = token.hi();
        // Whether the token ends its line and the next line is disabled. A disabled line starts
        // after the `\n` of a CRLF line break, so the `\r` before it is not disabled.
        let lf = if self.char_at(hi) == Some('\r') { hi + BytePos(1) } else { hi };
        let before_disabled_line = self.char_at(lf) == Some('\n')
            && self.inline_config.is_disabled(Span::new(lf, lf + BytePos(1)));
        // An enabled token that ends its line before a disabled one leaves the cursor before it,
        // so that the line break is copied with the disabled line instead of being consumed by
        // the separator that follows.
        if before_disabled_line && !self.inline_config.is_disabled(Span::new(hi - BytePos(1), hi)) {
            self.word(w);
            return;
        }
        self.cursor.advance_to(hi, true);
        if self.cursor.pos == hi && w.ends_with(' ') && matches!(self.char_at(hi), Some(' ' | '\t'))
        {
            self.cursor.advance(1);
        } else if before_disabled_line
            && !self.file.src[(hi.0 - self.file.start_pos.0) as usize..]
                .trim_start()
                .starts_with('/')
        {
            // The next copy starts with this line break, so a trailing space would end the line.
            // A comment there is printed with its own spacing instead.
            w = w.trim_end();
            // Skip the `\r` of a CRLF line break, as a copy cannot start before the disabled line.
            self.cursor.advance_to(lf, true);
        }
        if !w.is_empty() {
            self.word(w);
        }
    }

    fn print_sep(&mut self, sep: Separator) {
        if self.handle_span(
            self.cursor.span(self.cursor.pos + if self.is_at_crlf() { 2 } else { 1 }),
            true,
        ) {
            return;
        }

        self.print_sep_unhandled(sep);
    }

    fn print_sep_unhandled(&mut self, sep: Separator) {
        sep.print(&mut self.s);
        self.cursor_next_line();
    }

    fn print_ident(&mut self, ident: &ast::Ident) {
        if self.handle_span(ident.span, true) {
            return;
        }

        self.print_comments(ident.span.lo(), CommentConfig::skip_ws());
        self.word(ident.to_string());
    }

    fn print_inside_parens<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Self),
    {
        self.print_word("(");
        f(self);
        self.print_word(")");
    }

    /// Account for brace spacing and repeated whitespace, ignoring literal and comment text.
    ///
    /// The printer puts at most one space between tokens, so a run of spaces or tabs in the
    /// source, such as alignment padding, is measured as one column. Disabled code is copied as
    /// written, so its runs keep their width. `pos` is the position of `line` in the source.
    fn spacing_delta(
        &self,
        line: &str,
        pos: BytePos,
        in_block_comment: &mut bool,
        quote: &mut Option<u8>,
    ) -> isize {
        let bytes = line.as_bytes();
        let mut delta = 0;
        let mut i = 0;
        while i < bytes.len() {
            if let Some(delimiter) = *quote {
                match bytes[i] {
                    b'\\' => i = (i + 2).min(bytes.len()),
                    c if c == delimiter => {
                        *quote = None;
                        i += 1;
                    }
                    _ => i += 1,
                }
                continue;
            }
            if *in_block_comment {
                if bytes.get(i..i + 2) == Some(b"*/") {
                    *in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            match bytes[i] {
                b'/' if bytes.get(i + 1) == Some(&b'/') => break,
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    *in_block_comment = true;
                    i += 2;
                }
                delimiter @ (b'\'' | b'"') => {
                    *quote = Some(delimiter);
                    i += 1;
                }
                b' ' | b'\t' => {
                    let end = bytes[i..]
                        .iter()
                        .position(|b| !matches!(b, b' ' | b'\t'))
                        .map_or(bytes.len(), |n| i + n);
                    let run = Span::new(pos + BytePos(i as u32), pos + BytePos(end as u32));
                    // The caller already trims the spaces next to a block comment.
                    if end - i > 1
                        && !bytes[..i].ends_with(b"*/")
                        && !bytes[end..].starts_with(b"/*")
                        && !self.inline_config.is_disabled(run)
                    {
                        delta -= (end - i - 1) as isize;
                    }
                    i = end;
                }
                b'{' | b'}' => {
                    let inner = if bytes[i] == b'{' {
                        bytes.get(i + 1)
                    } else {
                        i.checked_sub(1).and_then(|j| bytes.get(j))
                    };
                    if let Some(&inner) = inner
                        && !matches!(inner, b'{' | b'}')
                    {
                        delta += match (matches!(inner, b' ' | b'\t'), self.config.bracket_spacing)
                        {
                            (true, false) => -1,
                            (false, true) => 1,
                            _ => 0,
                        };
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        delta
    }

    /// Measure integer type spelling from parsed types so identifiers and literal text do not
    /// affect the estimate.
    fn int_type_delta(&self, ty: &ast::Type<'_>) -> isize {
        match &ty.kind {
            ast::TypeKind::Elementary(
                ast::ElementaryType::Int(size) | ast::ElementaryType::UInt(size),
            ) => match (self.config.int_types, size.bits_raw()) {
                (IntTypes::Long, 0) => 3,
                (IntTypes::Short, 256) => -3,
                _ => 0,
            },
            ast::TypeKind::Array(array) => self.int_type_delta(&array.element),
            ast::TypeKind::Mapping(mapping) => {
                self.int_type_delta(&mapping.key) + self.int_type_delta(&mapping.value)
            }
            ast::TypeKind::Function(function) => {
                let params: isize = function
                    .parameters
                    .vars
                    .iter()
                    .map(|param| self.int_type_delta(&param.ty))
                    .sum();
                let returns: isize = function.returns.as_ref().map_or(0, |returns| {
                    returns.vars.iter().map(|ret| self.int_type_delta(&ret.ty)).sum()
                });
                params + returns
            }
            _ => 0,
        }
    }

    /// Records where the printed width of expressions differs from the source. `estimate_size` gets
    /// a span and no parsed expression, so it measures these differences by their position.
    fn record_expr_width_deltas<'ast>(&mut self, source_unit: &'ast ast::SourceUnit<'ast>) {
        let mut visitor = ExprWidthDeltas { state: self, deltas: Vec::new() };
        let _ = visitor.visit_source_unit(source_unit);
        let mut deltas = visitor.deltas;
        deltas.sort_unstable_by_key(|&(pos, _)| pos);
        self.expr_width_deltas = deltas;
    }

    fn estimate_type_size(&self, ty: &ast::Type<'_>) -> usize {
        self.estimate_size(ty.span).saturating_add_signed(self.int_type_delta(ty))
    }

    /// Estimates a parameter or return variable with its integer types spelled as printed.
    fn estimate_var_size(&self, var: &ast::VariableDefinition<'_>) -> usize {
        self.estimate_size(var.span).saturating_add_signed(self.int_type_delta(&var.ty))
    }

    fn estimate_size(&self, span: Span) -> usize {
        self.estimate_size_inner(span, false)
    }

    /// Call argument layout needs printed delimiter widths. Keep other layout decisions on their
    /// existing estimate so already stable source does not change formatting.
    fn estimate_call_args_size(&self, span: Span) -> usize {
        self.estimate_size_inner(span, true)
    }

    /// Parentheses and index brackets have no inner padding in the printed assignment.
    /// Keep comment-bearing expressions on their existing estimate.
    fn estimate_assignment_size(&self, span: Span) -> usize {
        self.estimate_size_inner(span, !self.has_comment_between(span.lo(), span.hi()))
    }

    fn estimate_size_inner(&self, span: Span, normalize_delimiters: bool) -> usize {
        if let Some(snip) = self.snippet(span) {
            let (mut size, mut first, mut prev_needs_space) = (0, true, false);
            let (mut in_block_comment, mut quote) = (false, None);

            for line in snip.lines() {
                let line = line.trim();
                // A blank line must not consume or reset the separator owed by the previous line.
                if line.is_empty() {
                    continue;
                }

                if prev_needs_space {
                    size += 1;
                } else if !first && let Some(char) = line.chars().next() {
                    // A line break or a space are required if this line:
                    // - starts with an operator.
                    // - starts with one of the ternary operators
                    // - starts with a bracket and fmt config forces bracket spacing.
                    match char {
                        '&' | '|' | '=' | '>' | '<' | '+' | '-' | '*' | '/' | '%' | '^' | '?'
                        | ':' => size += 1,
                        ')' | ']'
                            if self.config.bracket_spacing
                                && (!normalize_delimiters || quote.is_some()) =>
                        {
                            size += 1
                        }
                        '}' if self.config.bracket_spacing => size += 1,
                        _ => (),
                    }
                }
                first = false;

                // trim spaces before and after mixed comments
                let mut search = line;
                loop {
                    if let Some((lhs, comment)) = search.split_once(r#"/*"#) {
                        size += lhs.trim_end().len() + 2;
                        search = comment;
                    } else if let Some((comment, rhs)) = search.split_once(r#"*/"#) {
                        size += comment.len() + 2;
                        search = rhs;
                    } else {
                        size += search.trim().len();
                        break;
                    }
                }
                let offset = line.as_ptr() as usize - snip.as_ptr() as usize;
                let pos = span.lo() + BytePos(offset as u32);
                let spacing_delta =
                    self.spacing_delta(line, pos, &mut in_block_comment, &mut quote);
                size = size.saturating_add_signed(spacing_delta);

                // Next line requires a line break if this one:
                // - ends with a bracket and fmt config forces bracket spacing.
                // - ends with ',' a line break or a space are required.
                // - ends with ';' a line break is required.
                // - ends with an operator, mirroring lines that start with one.
                prev_needs_space = match line.chars().next_back() {
                    Some('{') => self.config.bracket_spacing,
                    Some('[' | '(') => {
                        self.config.bracket_spacing && (!normalize_delimiters || quote.is_some())
                    }
                    Some(',' | ';') => true,
                    Some(
                        '&' | '|' | '=' | '>' | '<' | '+' | '-' | '*' | '/' | '%' | '^' | '?' | ':',
                    ) => !line.ends_with("*/"),
                    _ => false,
                };
            }
            let first = self.expr_width_deltas.partition_point(|&(pos, _)| pos < span.lo());
            let expr_delta = self.expr_width_deltas[first..]
                .iter()
                .take_while(|&&(pos, _)| pos < span.hi())
                .map(|&(_, delta)| delta)
                .sum();
            return size.saturating_add_signed(expr_delta);
        }

        span.to_range().len()
    }

    fn same_source_line(&self, a: BytePos, b: BytePos) -> bool {
        self.source_line(a) == self.source_line(b)
    }
}

/// Comment-related methods.
impl<'sess> State<'sess, '_> {
    /// Returns `None` if the span is disabled and has been printed as-is.
    #[must_use]
    fn handle_comment(&mut self, cmnt: Comment, skip_break: bool) -> Option<Comment> {
        // A disabled comment that does not continue the previous disabled region (e.g. a
        // `disable-next-line` right after a `disable-line`) must be laid out like the enabled case.
        let continues_disabled_region = !self.cursor.enabled
            && self.inline_config.is_disabled(self.cursor.span(cmnt.span.hi()));
        if !continues_disabled_region {
            if self.inline_config.is_disabled(cmnt.span) {
                // The comment is copied verbatim below, which appends it to whatever was printed
                // last. An isolated comment had a line of its own in the source, so give it that
                // line back rather than gluing it to the previous statement. Anything printed after
                // a `//` comment also needs a new line, or it becomes part of that comment.
                let after_line_comment = matches!(self.last_token(), Some(Token::String(s))
                    if s.lines().last().is_some_and(|l| l.trim_start().starts_with("//")));
                if cmnt.style.is_isolated() || after_line_comment {
                    self.hardbreak_if_not_bol();
                } else if cmnt.style.is_trailing() && !self.last_token_is_space() {
                    self.nbsp();
                }
                self.print_span_cold(cmnt.span);
                if !skip_break && (cmnt.style.is_isolated() || cmnt.style.is_trailing()) {
                    self.print_sep(Separator::Hardbreak);
                }
                return None;
            }
        } else if self.print_span_if_disabled(cmnt.span) {
            if !skip_break && (cmnt.style.is_isolated() || cmnt.style.is_trailing()) {
                self.print_sep(Separator::Hardbreak);
            }
            return None;
        }
        Some(cmnt)
    }

    /// Prints comments that are before the given position.
    ///
    /// Returns `Some` with the style of the last comment printed, or `None` if no comment was
    /// printed.
    fn print_comments(&mut self, pos: BytePos, mut config: CommentConfig) -> Option<CommentStyle> {
        let mut last_style: Option<CommentStyle> = None;
        let mut is_leading = true;
        let config_cache = config;
        let mut buffered_blank = None;
        let mut previous_mixed_at_bol = false;
        let mut previous_line_doc = false;
        let mut previous_hi = None;
        while self.peek_comment().is_some_and(|c| c.pos() < pos) {
            let mut cmnt = self.next_comment().unwrap();
            let style_cache = cmnt.style;

            // Merge consecutive line doc comments when converting to block style
            if self.config.docs_style == foundry_config::fmt::DocCommentStyle::Block
                && cmnt.is_doc
                && cmnt.kind == ast::CommentKind::Line
                && !self.preserve_doc_comment(&cmnt)
            {
                let mut ref_line = self.source_line(cmnt.span.hi());
                while let Some(next_cmnt) = self.peek_comment() {
                    if !next_cmnt.is_doc
                        || next_cmnt.kind != ast::CommentKind::Line
                        || self.preserve_doc_comment(next_cmnt)
                        || ref_line + 1 != self.source_line(next_cmnt.span.lo())
                    {
                        break;
                    }

                    let next_to_merge = self.next_comment().unwrap();
                    cmnt.lines.extend(next_to_merge.lines);
                    cmnt.span = cmnt.span.to(next_to_merge.span);
                    ref_line += 1;
                }
            }

            // Ensure breaks are never skipped when there are multiple comments
            if self.peek_comment_before(pos).is_some() {
                config.iso_no_break = false;
                config.trailing_no_break = false;
            }

            // Handle disabled comments
            let Some(mut cmnt) = self.handle_comment(
                cmnt,
                if style_cache.is_isolated() {
                    config.iso_no_break
                } else {
                    config.trailing_no_break
                },
            ) else {
                last_style = Some(style_cache);
                continue;
            };

            if cmnt.style.is_blank() {
                match config.skip_blanks {
                    Some(Skip::All) => continue,
                    Some(Skip::Leading { resettable: true }) if is_leading => continue,
                    Some(Skip::Leading { resettable: false }) if last_style.is_none() => continue,
                    Some(Skip::Trailing) => {
                        buffered_blank = Some(cmnt);
                        continue;
                    }
                    _ => (),
                }
            // Never print blank lines after docs comments
            } else if !cmnt.is_doc {
                is_leading = false;
            }

            if let Some(blank) = buffered_blank.take() {
                self.print_comment(blank, config);
            }

            if previous_mixed_at_bol
                && cmnt.style.is_trailing()
                && matches!(cmnt.kind, ast::CommentKind::Line)
            {
                self.hardbreak_if_not_bol();
            }

            // A comment that follows another one on its source line is not on a line of its own,
            // even without code before it, so it trails the previous comment.
            if self.config.docs_style == DocCommentStyle::Line
                && cmnt.style.is_isolated()
                && !self.is_bol_or_only_ind()
                && previous_hi
                    .is_some_and(|hi| self.source_line(hi) == self.source_line(cmnt.span.lo()))
            {
                cmnt.style = CommentStyle::Trailing;
            }
            // A trailing comment moved onto its own line is isolated on the next run.
            // Use that style now so following comments receive the same indentation.
            if cmnt.style.is_trailing() && self.is_bol_or_only_ind() {
                cmnt.style = CommentStyle::Isolated;
            }
            // Likewise for a block doc comment printed as `///` that starts a line, or that has no
            // code beside it in the source and so gets a line of its own. An empty one prints
            // nothing, so it stays mixed.
            if cmnt.style.is_mixed()
                && self.is_line_style_block_doc(&cmnt)
                && (self.is_bol_or_only_ind()
                    || (!config.iso_no_break && self.has_no_code_on_its_lines(cmnt.span)))
            {
                cmnt.style = CommentStyle::Isolated;
            }

            // A mixed comment after code, followed by a doc comment that is printed as `///` and
            // ends the line, is trailing on the next run, so print it that way now.
            let ends_line_at = |this: &Self, n: usize| {
                this.comments
                    .iter()
                    .take_while(|c| c.pos() < pos)
                    .filter(|c| !c.style.is_blank())
                    .nth(n)
                    .is_some_and(|c| {
                        c.style.is_mixed()
                            && this.is_line_style_block_doc(c)
                            && !this.keeps_line_style_block_doc(c)
                    })
            };
            if cmnt.style.is_mixed() && !self.is_bol_or_only_ind() && ends_line_at(self, 0) {
                cmnt.style = CommentStyle::Trailing;
            }
            let next_trails = ends_line_at(self, 1);

            // Handle mixed with follow-up comment
            if cmnt.style.is_mixed() {
                if let Some(cmnt) = self.peek_comment_before(pos) {
                    config.mixed_no_break_prev = true;
                    config.mixed_no_break_post = true;
                    config.mixed_post_nbsp = false;
                    // The separator within a run of mixed comments must never break, even with
                    // `wrap_comments`: a breakable space inside a broken consistent box always
                    // breaks, which splits the run and reclassifies its comments on the next run.
                    if cmnt.style.is_mixed() && !next_trails {
                        config = config.mixed_post_glued();
                    }
                }

                // Ensure consecutive mixed comments don't have a double-space
                if last_style.is_some_and(|s| s.is_mixed()) {
                    config.mixed_no_break_prev = true;
                    config.mixed_no_break_post = true;
                    config.mixed_prev_space = false;
                }
                // With line doc style, a mixed comment that starts a line after a `///` comment
                // gets the same offset as an isolated one, which it may be on the next run.
                if config.offset != 0 && previous_line_doc && self.is_bol_or_only_ind() {
                    self.offset(config.offset);
                }
            } else if config.offset != 0
                && cmnt.style.is_isolated()
                && last_style.is_some_and(|s| s.is_isolated())
            {
                self.offset(config.offset);
            }

            last_style = Some(cmnt.style);
            previous_mixed_at_bol = cmnt.style.is_mixed() && self.is_bol_or_only_ind();
            previous_hi = Some(cmnt.span.hi());
            // Line style prints every non-empty isolated doc comment as `///`.
            previous_line_doc = self.config.docs_style == DocCommentStyle::Line
                && cmnt.is_doc
                && cmnt.style.is_isolated()
                && (cmnt.kind == ast::CommentKind::Line || cmnt.lines.len() > 2);
            self.print_comment(cmnt, config);
            config = config_cache;
        }
        last_style
    }

    /// Prints a line, wrapping it if it starts with the given prefix.
    fn print_wrapped_line(
        &mut self,
        line: &str,
        prefix: &'static str,
        break_offset: isize,
        is_doc: bool,
    ) {
        if !line.starts_with(prefix) {
            self.word(line.to_owned());
            return;
        }

        fn post_break_prefix(prefix: &'static str, has_content: bool) -> &'static str {
            if !has_content {
                return prefix;
            }
            match prefix {
                "///" => "/// ",
                "//" => "// ",
                "/*" => "/* ",
                " *" => " * ",
                _ => prefix,
            }
        }

        self.ibox(0);
        self.word(prefix);

        let content = &line[prefix.len()..];
        let content = if is_doc {
            // Doc comments preserve leading whitespaces (right after the prefix) as nbps.
            let ws_len = content
                .char_indices()
                .take_while(|(_, c)| c.is_whitespace())
                .last()
                .map_or(0, |(idx, c)| idx + c.len_utf8());
            let (leading_ws, rest) = content.split_at(ws_len);
            if !leading_ws.is_empty() {
                self.word(leading_ws.to_owned());
            }
            rest
        } else {
            // Non-doc comments: replace first whitespace with nbsp, rest of content continues
            if let Some(first_char) = content.chars().next() {
                if first_char.is_whitespace() {
                    self.nbsp();
                    &content[first_char.len_utf8()..]
                } else {
                    content
                }
            } else {
                ""
            }
        };

        let post_break = post_break_prefix(prefix, !content.is_empty());

        // Process content character by character to preserve consecutive whitespaces
        let (mut chars, mut current_word) = (content.chars().peekable(), String::new());
        while let Some(ch) = chars.next() {
            if ch.is_whitespace() {
                // Print current word
                if !current_word.is_empty() {
                    self.word(std::mem::take(&mut current_word));
                }

                // Preserve multiple spaces while adding a single break
                let mut ws_count = 1;
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    ws_count += 1;
                    chars.next();
                }
                self.s.scan_break(BreakToken {
                    offset: break_offset,
                    blank_space: ws_count,
                    post_break: if post_break.starts_with("/*") { None } else { Some(post_break) },
                    ..Default::default()
                });
                continue;
            }

            current_word.push(ch);
        }

        // Print final word
        if !current_word.is_empty() {
            self.word(current_word);
        }

        self.end();
    }

    /// Merges consecutive line comments to avoid orphan words.
    fn merge_comment_lines<'a>(&self, lines: &'a [String], prefix: &str) -> Vec<Cow<'a, str>> {
        // Do not apply smart merging to block comments
        if lines.len() < 2 || !prefix.starts_with("//") {
            return lines.iter().map(|line| Cow::Borrowed(line.as_str())).collect();
        }

        let mut result = Vec::new();
        let mut i = 0;

        while i < lines.len() {
            let current_line = &lines[i];

            // Keep empty lines, and non-prefixed lines, untouched
            if current_line.trim().is_empty() || !current_line.starts_with(prefix) {
                result.push(Cow::Borrowed(current_line.as_str()));
                i += 1;
                continue;
            }

            if i + 1 < lines.len() {
                let next_line = &lines[i + 1];

                // Check if next line has the same prefix and is not empty.
                if next_line.starts_with(prefix) && !next_line.trim().is_empty() {
                    let next_content = next_line[prefix.len()..].trim_start();

                    // Keep each NatSpec tag on its own doc-comment line. Merging a wrapped
                    // `@dev`/`@param` line with the following tag changes the tag boundary.
                    if next_content.starts_with('@') {
                        result.push(Cow::Borrowed(current_line.as_str()));
                        i += 1;
                        continue;
                    }

                    // Only merge if the current line doesn't fit within available width
                    if estimate_line_width(current_line, self.config.tab_width) > self.space_left()
                    {
                        // Merge the lines and let the wrapper handle breaking if needed
                        result.push(Cow::Owned(format!("{current_line} {next_content}")));

                        // Skip both lines since they are merged
                        i += 2;
                        continue;
                    }
                }
            }

            // No merge possible, keep the line as-is
            result.push(Cow::Borrowed(current_line.as_str()));
            i += 1;
        }

        result
    }

    fn print_comment(&mut self, mut cmnt: Comment, mut config: CommentConfig) {
        self.cursor.advance_to(cmnt.span.hi(), true);

        let preserve = self.preserve_doc_comment(&cmnt);
        let mut wrap_comments = self.config.wrap_comments && !preserve;
        // With `docs_style = "line"`, a block doc comment after code may stay a block, since
        // `///` would swallow the code after it. It is glued to the code on both sides and kept on
        // one line, so that the next run classifies it the same way.
        let mut glue = false;
        if cmnt.is_doc && !preserve {
            if !self.is_bol_or_only_ind() && self.keeps_line_style_block_doc(&cmnt) {
                glue = true;
                if let [_, line, _] = &cmnt.lines[..] {
                    let content = line.trim_start().strip_prefix('*').unwrap_or(line).trim();
                    cmnt.lines = vec![format!("/** {content} */")];
                    wrap_comments = false;
                }
            } else {
                cmnt = style_doc_comment(self.config.docs_style, cmnt);
            }
        }

        match cmnt.style {
            CommentStyle::Mixed => {
                let Some(prefix) = cmnt.prefix() else { return };
                let never_break = self.last_token_is_neverbreak();
                let starts_line = self.is_bol_or_only_ind() || self.last_token_is_break();
                if cmnt.kind == ast::CommentKind::Line && !self.is_bol_or_only_ind() {
                    // A block doc comment converted to `///` after code starts its own line, or it
                    // would be trailing and move on the next run.
                    self.s.trim_trailing_space();
                    config.hardbreak(&mut self.s);
                } else if !self.is_bol_or_only_ind() {
                    match (
                        never_break || config.mixed_no_break_prev || glue,
                        config.mixed_prev_space,
                    ) {
                        (false, true) => config.space(&mut self.s),
                        (false, false) => config.zerobreak(&mut self.s),
                        (true, true) => self.nbsp(),
                        (true, false) => (),
                    };
                }
                if wrap_comments {
                    // Merge and wrap comments
                    if starts_line {
                        self.ibox(config.offset);
                    }
                    let merged_lines = self.merge_comment_lines(&cmnt.lines, prefix);
                    for (pos, line) in merged_lines.into_iter().delimited() {
                        self.print_wrapped_line(&line, prefix, 0, cmnt.is_doc);
                        if !pos.is_last {
                            self.hardbreak();
                        }
                    }
                    if starts_line {
                        self.end();
                    }
                } else {
                    // Match the opening-column normalization of continuation lines.
                    self.visual_align();
                    for (pos, line) in cmnt.lines.into_iter().delimited() {
                        if !line.is_empty() {
                            self.word(line);
                        }
                        if !pos.is_last {
                            self.hardbreak();
                        }
                    }
                    self.end();
                }
                if cmnt.kind == ast::CommentKind::Line {
                    // A block doc comment converted to `///` must end its line.
                    config.hardbreak(&mut self.s);
                    self.cursor.advance(1);
                } else if glue && (config.mixed_post_nbsp || !config.mixed_no_break_post) {
                    // A space that never breaks, but is dropped when a later break ends the line.
                    self.s.scan_break(BreakToken {
                        blank_space: 1,
                        never_break: true,
                        ..Default::default()
                    });
                    self.cursor.advance(1);
                } else if config.mixed_post_nbsp {
                    if config.mixed_post_glued {
                        self.nbsp();
                    } else {
                        config.nbsp_or_space(wrap_comments, &mut self.s);
                    }
                    self.cursor.advance(1);
                } else if !config.mixed_no_break_post {
                    config.space(&mut self.s);
                    self.cursor.advance(1);
                }
            }
            CommentStyle::Isolated => {
                let Some(mut prefix) = cmnt.prefix() else { return };
                if !config.iso_no_break {
                    // With line doc style, a line comment here may be a `///` converted from a
                    // block doc comment after code, so drop the space left before it.
                    if self.config.docs_style == DocCommentStyle::Line
                        && cmnt.kind == ast::CommentKind::Line
                        && !self.is_bol_or_only_ind()
                    {
                        self.s.trim_trailing_space();
                    }
                    config.hardbreak_if_not_bol(self.is_bol_or_only_ind(), &mut self.s);
                }

                if wrap_comments {
                    // Merge and wrap comments
                    let merged_lines = self.merge_comment_lines(&cmnt.lines, prefix);
                    for (pos, line) in merged_lines.into_iter().delimited() {
                        let hb = |this: &mut Self| {
                            this.hardbreak();
                            if pos.is_last {
                                this.cursor.next_line(this.is_at_crlf());
                            }
                        };
                        if line.is_empty() {
                            hb(self);
                            continue;
                        }
                        if pos.is_first {
                            self.ibox(config.offset);
                            if cmnt.is_doc && matches!(prefix, "/**") {
                                self.word(prefix);
                                hb(self);
                                prefix = " * ";
                                continue;
                            }
                        }

                        self.print_wrapped_line(&line, prefix, 0, cmnt.is_doc);

                        if pos.is_last {
                            self.end();
                            if !config.iso_no_break {
                                hb(self);
                            }
                        } else {
                            hb(self);
                        }
                    }
                } else {
                    // No wrapping, print as-is
                    for (pos, line) in cmnt.lines.into_iter().delimited() {
                        let hb = |this: &mut Self| {
                            this.hardbreak();
                            if pos.is_last {
                                this.cursor.next_line(this.is_at_crlf());
                            }
                        };
                        if line.is_empty() {
                            hb(self);
                            continue;
                        }
                        if pos.is_first {
                            self.ibox(config.offset);
                            if cmnt.is_doc && matches!(prefix, "/**") {
                                self.word(prefix);
                                hb(self);
                                prefix = " * ";
                                continue;
                            }
                        }

                        self.word(line);

                        if pos.is_last {
                            self.end();
                            if !config.iso_no_break {
                                hb(self);
                            }
                        } else {
                            hb(self);
                        }
                    }
                }
            }
            CommentStyle::Trailing => {
                let Some(prefix) = cmnt.prefix() else { return };
                self.neverbreak();
                if !self.is_bol_or_only_ind() {
                    self.nbsp();
                }

                if !wrap_comments && cmnt.lines.len() == 1 {
                    self.word(cmnt.lines.pop().unwrap());
                } else if wrap_comments {
                    if cmnt.is_doc || matches!(cmnt.kind, ast::CommentKind::Line) {
                        config.offset = 0;
                    } else {
                        config.offset = self.ind;
                    }
                    for (lpos, line) in cmnt.lines.into_iter().delimited() {
                        if !line.is_empty() {
                            self.print_wrapped_line(&line, prefix, config.offset, cmnt.is_doc);
                        }
                        if !lpos.is_last {
                            config.hardbreak(&mut self.s);
                        }
                    }
                } else {
                    self.visual_align();
                    for (pos, line) in cmnt.lines.into_iter().delimited() {
                        if !line.is_empty() {
                            self.word(line);
                            if !pos.is_last {
                                self.hardbreak();
                            }
                        }
                    }
                    self.end();
                }

                if !config.trailing_no_break {
                    self.print_sep(Separator::Hardbreak);
                }
            }

            CommentStyle::BlankLine => {
                // Pre-requisite: ensure that blank links are printed at the beginning of new line.
                if !self.last_token_is_break() && !self.is_bol_or_only_ind() {
                    config.hardbreak(&mut self.s);
                    self.cursor.next_line(self.is_at_crlf());
                }

                // We need to do at least one, possibly two hardbreaks.
                let twice = match self.last_token() {
                    Some(Token::String(s)) => ";" == s,
                    Some(Token::Begin(_)) => true,
                    Some(Token::End) => true,
                    _ => false,
                };
                if twice {
                    config.hardbreak(&mut self.s);
                    self.cursor.next_line(self.is_at_crlf());
                }
                config.hardbreak(&mut self.s);
                self.cursor.next_line(self.is_at_crlf());
            }
        }
    }

    fn peek_comment<'b>(&'b self) -> Option<&'b Comment>
    where
        'sess: 'b,
    {
        self.comments.peek()
    }

    fn peek_comment_before<'b>(&'b self, pos: BytePos) -> Option<&'b Comment>
    where
        'sess: 'b,
    {
        self.comments.iter().take_while(|c| c.pos() < pos).find(|c| !c.style.is_blank())
    }

    /// Returns `true` if the next comment is a mixed comment that starts before the given
    /// position.
    fn peek_mixed_comment_before(&self, pos: Option<BytePos>) -> bool {
        pos.is_some_and(|pos| {
            self.peek_comment().is_some_and(|cmnt| cmnt.pos() < pos && cmnt.style.is_mixed())
        })
    }

    fn has_comment_before_with<F>(&self, pos: BytePos, f: F) -> bool
    where
        F: FnMut(&Comment) -> bool,
    {
        self.comments.iter().take_while(|c| c.pos() < pos).any(f)
    }

    fn peek_comment_between<'b>(&'b self, pos_lo: BytePos, pos_hi: BytePos) -> Option<&'b Comment>
    where
        'sess: 'b,
    {
        self.comments
            .iter()
            .skip_while(|c| c.pos() < pos_lo)
            .take_while(|c| c.pos() < pos_hi)
            .find(|c| !c.style.is_blank())
    }

    fn has_comment_between(&self, start_pos: BytePos, end_pos: BytePos) -> bool {
        self.has_comment_before_with(end_pos, |c| c.pos() > start_pos)
    }

    fn has_breakable_comment_between(&self, start_pos: BytePos, end_pos: BytePos) -> bool {
        start_pos < end_pos && self.peek_comment_between(start_pos, end_pos).is_some()
    }

    pub(crate) fn next_comment(&mut self) -> Option<Comment> {
        self.comments.next()
    }

    fn peek_trailing_comment<'b>(
        &'b self,
        span_pos: BytePos,
        next_pos: Option<BytePos>,
    ) -> Option<&'b Comment>
    where
        'sess: 'b,
    {
        self.comments.peek_trailing_in_file(self.file, span_pos, next_pos).map(|(cmnt, _)| cmnt)
    }

    fn print_trailing_comment_inner(
        &mut self,
        span_pos: BytePos,
        next_pos: Option<BytePos>,
        config: Option<CommentConfig>,
    ) -> bool {
        let mut printed = 0;
        if let Some((_, n)) = self.comments.peek_trailing_in_file(self.file, span_pos, next_pos) {
            let config =
                config.unwrap_or(CommentConfig::skip_ws().mixed_no_break().mixed_prev_space());
            while printed <= n {
                let cmnt = self.comments.next().unwrap();
                if let Some(cmnt) = self.handle_comment(cmnt, config.trailing_no_break) {
                    self.print_comment(cmnt, config);
                };
                printed += 1;
            }
        }
        printed != 0
    }

    fn print_trailing_comment(&mut self, span_pos: BytePos, next_pos: Option<BytePos>) -> bool {
        self.print_trailing_comment_inner(span_pos, next_pos, None)
    }

    fn print_trailing_comment_no_break(&mut self, span_pos: BytePos, next_pos: Option<BytePos>) {
        self.print_trailing_comment_inner(
            span_pos,
            next_pos,
            Some(CommentConfig::skip_ws().trailing_no_break().mixed_no_break().mixed_prev_space()),
        );
    }

    fn print_remaining_comments(&mut self, skip_leading_ws: bool) {
        // If there aren't any remaining comments, then we need to manually
        // make sure there is a line break at the end.
        if self.peek_comment().is_none() && !self.is_bol_or_only_ind() {
            self.hardbreak();
            return;
        }

        let mut is_leading = true;
        while let Some(cmnt) = self.next_comment() {
            if cmnt.style.is_blank() && skip_leading_ws && is_leading {
                continue;
            }

            is_leading = false;
            if let Some(cmnt) = self.handle_comment(cmnt, false) {
                self.print_comment(cmnt, CommentConfig::default());
            } else if self.peek_comment().is_none() && !self.is_bol_or_only_ind() {
                self.hardbreak();
            }
        }
    }

    /// Keeps directive syntax and NatSpec attachment intact across all comment printing paths.
    fn preserve_doc_comment(&self, cmnt: &Comment) -> bool {
        self.directive_doc_groups.iter().any(|span| span.contains(cmnt.span))
    }

    fn directive_doc_groups(file: &SourceFile, comments: &Comments) -> Vec<Span> {
        let line = |pos| file.lookup_line(file.relative_position(pos)).unwrap();
        let mut groups = Vec::new();
        let mut comments = comments.iter().peekable();
        while let Some(cmnt) = comments.next() {
            if !cmnt.is_doc || cmnt.kind != ast::CommentKind::Line {
                continue;
            }

            let mut span = cmnt.span;
            let mut has_directive = cmnt.format_directives().next().is_some();
            while let Some(next) = comments.peek()
                && next.is_doc
                && next.kind == ast::CommentKind::Line
                && next.style.is_isolated()
                && line(span.hi()) + 1 == line(next.span.lo())
            {
                has_directive |= next.format_directives().next().is_some();
                span = span.to(next.span);
                comments.next();
            }
            if has_directive {
                groups.push(span);
            }
        }
        groups
    }
}

#[derive(Clone, Copy)]
enum Skip {
    All,
    Leading { resettable: bool },
    Trailing,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct CommentConfig {
    // Config: all
    skip_blanks: Option<Skip>,
    offset: isize,

    // Config: isolated comments
    iso_no_break: bool,
    // Config: trailing comments
    trailing_no_break: bool,
    // Config: mixed comments
    mixed_prev_space: bool,
    mixed_post_nbsp: bool,
    /// Makes `mixed_post_nbsp` emit a hard space even with `wrap_comments`, which would
    /// otherwise use a breakable one. Required when the comment is glued to a closing token, as
    /// a break in between detaches it and reclassifies the comment on the next run.
    mixed_post_glued: bool,
    mixed_no_break_prev: bool,
    mixed_no_break_post: bool,
}

impl CommentConfig {
    pub(crate) fn skip_ws() -> Self {
        Self { skip_blanks: Some(Skip::All), ..Default::default() }
    }

    /// Config for comments that are the sole content of an otherwise empty block, so that they
    /// are surrounded by spaces: `{ /* comment */ }`.
    pub(crate) fn empty_block() -> Self {
        Self::skip_ws().mixed_no_break().mixed_prev_space().mixed_post_glued()
    }

    pub(crate) fn skip_leading_ws(resettable: bool) -> Self {
        Self { skip_blanks: Some(Skip::Leading { resettable }), ..Default::default() }
    }

    pub(crate) fn skip_trailing_ws() -> Self {
        Self { skip_blanks: Some(Skip::Trailing), ..Default::default() }
    }

    pub(crate) const fn offset(mut self, off: isize) -> Self {
        self.offset = off;
        self
    }

    pub(crate) const fn no_breaks(mut self) -> Self {
        self.iso_no_break = true;
        self.trailing_no_break = true;
        self.mixed_no_break_prev = true;
        self.mixed_no_break_post = true;
        self
    }

    pub(crate) const fn trailing_no_break(mut self) -> Self {
        self.trailing_no_break = true;
        self
    }

    pub(crate) const fn mixed_no_break(mut self) -> Self {
        self.mixed_no_break_prev = true;
        self.mixed_no_break_post = true;
        self
    }

    pub(crate) const fn mixed_no_break_post(mut self) -> Self {
        self.mixed_no_break_post = true;
        self
    }

    pub(crate) const fn mixed_prev_space(mut self) -> Self {
        self.mixed_prev_space = true;
        self
    }

    pub(crate) const fn mixed_post_nbsp(mut self) -> Self {
        self.mixed_post_nbsp = true;
        self
    }

    pub(crate) const fn mixed_post_glued(mut self) -> Self {
        self.mixed_post_nbsp = true;
        self.mixed_post_glued = true;
        self
    }

    pub(crate) fn hardbreak_if_not_bol(&self, is_bol: bool, p: &mut pp::Printer) {
        if self.offset != 0 && !is_bol {
            self.hardbreak(p);
        } else {
            p.hardbreak_if_not_bol();
        }
    }

    pub(crate) fn hardbreak(&self, p: &mut pp::Printer) {
        p.break_offset(SIZE_INFINITY as usize, self.offset);
    }

    pub(crate) fn space(&self, p: &mut pp::Printer) {
        p.break_offset(1, self.offset);
    }

    pub(crate) fn nbsp_or_space(&self, breaks: bool, p: &mut pp::Printer) {
        if breaks {
            self.space(p);
        } else {
            p.nbsp();
        }
    }

    pub(crate) fn zerobreak(&self, p: &mut pp::Printer) {
        p.break_offset(0, self.offset);
    }
}

fn snippet_with_tabs(s: &str, tab_width: usize) -> String {
    let mut formatted = String::with_capacity(s.len());
    for line in s.split_inclusive('\n') {
        let (line, has_newline) =
            line.strip_suffix('\n').map_or((line, false), |line| (line, true));
        let line = line.strip_suffix('\r').unwrap_or(line);
        line_with_tabs(&mut formatted, line, tab_width, None);
        if has_newline {
            formatted.push('\n');
        }
    }

    formatted
}

/// Formats a doc comment with the requested style.
///
/// NOTE: assumes comments have already been normalized.
fn style_doc_comment(style: DocCommentStyle, mut cmnt: Comment) -> Comment {
    match style {
        DocCommentStyle::Line if cmnt.kind == ast::CommentKind::Block => {
            let mut new_lines = Vec::new();
            for (pos, line) in cmnt.lines.iter().delimited() {
                if pos.is_first || pos.is_last {
                    // Skip the opening '/**' and closing '*/' lines
                    continue;
                }

                // Convert ' * {content}' to '/// {content}'. solc ends a line comment at any
                // Unicode line terminator, not only at `\r` and `\n`, so print the ones inside the
                // content as spaces.
                let line =
                    line.replace(['\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'], " ");
                let trimmed = line.trim_start();
                if let Some(content) = trimmed.strip_prefix('*') {
                    new_lines.push(format!("///{content}"));
                } else if !trimmed.is_empty() {
                    new_lines.push(format!("/// {trimmed}"));
                }
            }

            cmnt.lines = new_lines;
            cmnt.kind = ast::CommentKind::Line;
            cmnt
        }
        // A line that contains `*/` would end the block early, so its group keeps the line style.
        DocCommentStyle::Block
            if cmnt.kind == ast::CommentKind::Line
                && !cmnt.lines.iter().any(|line| line.contains("*/")) =>
        {
            let mut new_lines = vec!["/**".to_string()];

            for line in &cmnt.lines {
                // Convert '/// {content}' to ' * {content}'
                new_lines.push(format!(" *{content}", content = &line[3..]))
            }

            new_lines.push(" */".to_string());
            cmnt.lines = new_lines;
            cmnt.kind = ast::CommentKind::Block;
            cmnt
        }
        // Otherwise, no conversion needed.
        _ => cmnt,
    }
}
