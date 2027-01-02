#![allow(clippy::too_many_arguments)]
use crate::{
    FormatterConfig, InlineConfig,
    pp::{self, BreakToken, SIZE_INFINITY, Token},
    state::sol::BinOpGroup,
};
use foundry_common::{
    comments::{
        Comment, CommentStyle, Comments, estimate_line_width, inline_config::InlineConfigItem,
        line_with_tabs,
    },
    iter::IterDelimited,
};
use foundry_config::fmt::{DocCommentStyle, IndentStyle, IntTypes};
use solar::parse::{
    Cursor,
    ast::{self, Span, Visit},
    interface::{BytePos, data_structures::Never, source_map::SourceFile},
    lexer::token::RawTokenKind,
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
    /// Start of each type in an expression, with the width that the printed spelling of its
    /// integer types adds, in source order.
    expr_int_types: Vec<(BytePos, isize)>,
    /// Gaps in lists with comments that break the list, in source order.
    breaking_gaps: Vec<Span>,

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
    // The start of the member or call chain whose links are already indented.
    indented_chain: Option<BytePos>,
    // Whether inside an `emit` or `revert` call with a qualified path, or not.
    emit_or_revert: bool,
    // Whether inside a variable initialization expression, or not.
    var_init: bool,
    // Whether assignments belong to a certified inline body or a normalized sizing probe.
    inline_assignments: bool,
    // Whether inside a Yul block that is printed on one line.
    inline_yul_block: bool,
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

/// Collects the types in expressions whose integer types the printer respells.
struct ExprIntTypes<'a, 'sess, 'ast> {
    state: &'a State<'sess, 'ast>,
    types: Vec<(BytePos, isize)>,
}

impl<'ast> Visit<'ast> for ExprIntTypes<'_, '_, '_> {
    type BreakValue = Never;

    fn visit_expr(&mut self, expr: &'ast ast::Expr<'ast>) -> ControlFlow<Self::BreakValue> {
        if let ast::ExprKind::New(ty) | ast::ExprKind::Type(ty) | ast::ExprKind::TypeCall(ty) =
            &expr.kind
            && let delta = self.state.int_type_delta(ty)
            && delta != 0
        {
            self.types.push((ty.span.lo(), delta));
        }
        self.walk_expr(expr)
    }
}

/// Collects the gaps in lists with comments that break the list, which are those beside the
/// arguments of calls and behind the last item of arrays.
struct BreakingGaps<'a, 'sess, 'ast> {
    state: &'a State<'sess, 'ast>,
    gaps: Vec<Span>,
}

impl BreakingGaps<'_, '_, '_> {
    /// Visits the gaps before, between and behind the items.
    fn visit_list(&mut self, list: Span, items: impl Iterator<Item = Span>) {
        let mut visit_gap = |gap: Span| {
            if self.state.snippet(gap).is_some_and(|gap| gap.contains('/')) {
                self.gaps.push(gap);
            }
        };
        let mut rest = list;
        for item in items {
            visit_gap(rest.with_hi(item.lo()));
            rest = rest.with_lo(item.hi());
        }
        // A list without items does not break at its comments.
        if rest != list {
            visit_gap(rest);
        }
    }
}

impl<'ast> Visit<'ast> for BreakingGaps<'_, '_, '_> {
    type BreakValue = Never;

    fn visit_expr(&mut self, expr: &'ast ast::Expr<'ast>) -> ControlFlow<Self::BreakValue> {
        // Comments before the brackets are printed inside of them.
        let list = |callee: &ast::Expr<'_>| expr.span.with_lo(callee.span.hi());
        let named_arg = |arg: &ast::NamedArg<'_>| arg.name.span.to(arg.value.span);
        match &expr.kind {
            ast::ExprKind::Call(callee, args) => match &args.kind {
                ast::CallArgsKind::Unnamed(args) => {
                    self.visit_list(list(callee), args.iter().map(|arg| arg.span));
                }
                ast::CallArgsKind::Named(args) => {
                    self.visit_list(list(callee), args.iter().map(named_arg));
                }
            },
            ast::ExprKind::CallOptions(callee, args) => {
                self.visit_list(list(callee), args.iter().map(named_arg));
            }
            ast::ExprKind::Payable(args) => {
                self.visit_list(expr.span, args.exprs().map(|arg| arg.span));
            }
            // Only comments behind the last item break an array.
            ast::ExprKind::Array(items) if let Some(last) = items.last() => {
                self.visit_list(expr.span.with_lo(last.span.lo()), std::iter::once(last.span));
            }
            _ => (),
        }
        self.walk_expr(expr)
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
        let directive_doc_groups = Self::directive_doc_groups(file, &comments, &inline_config);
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
            expr_int_types: Vec::new(),
            breaking_gaps: Vec::new(),
            has_crlf: false,
            contract: None,
            single_line_stmt: None,
            call_with_opts_and_args: false,
            chained_named_call: None,
            skip_index_break: false,
            indented_chain: None,
            binary_expr: None,
            return_bin_expr: false,
            emit_or_revert: false,
            var_init: false,
            inline_assignments: false,
            inline_yul_block: false,
            block_depth: 0,
            call_stack: CallStack::default(),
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
        self.cursor.pos = self.skip_trailing_spaces(self.cursor.pos);
        if self.cursor.enabled || matches!(self.char_at(self.cursor.pos), Some('\n' | '\r')) {
            self.cursor.next_line(self.is_at_crlf());
            // The next line may be a blank one.
            self.cursor.pos = self.skip_trailing_spaces(self.cursor.pos);
        }
    }

    /// Returns the source from `pos` on. The cursor may already be past the end of the file.
    fn src_from(&self, pos: BytePos) -> &str {
        self.file.src.get((pos.0 - self.file.start_pos.0) as usize..).unwrap_or_default()
    }

    /// Advances the cursor past the blank lines it is at, as a single printed one stands for all.
    fn cursor_skip_blank_lines(&mut self) {
        let src = self.src_from(self.cursor.pos);
        if let Some(line_break) = src[..src.len() - src.trim_start().len()].rfind('\n') {
            self.cursor.advance(line_break as u32 + 1);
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

    /// Returns the space of a whole line at the current block depth, of which the printer keeps a
    /// minimum behind any indentation.
    fn line_space(&self) -> usize {
        self.max_space_left(0).max(pp::MIN_SPACE as usize)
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

    /// Returns the position of the line break or the end of the file behind `pos` if there are only
    /// spaces before it, which are not printed. Otherwise, returns `pos`.
    fn skip_trailing_spaces(&self, pos: BytePos) -> BytePos {
        let src = self.src_from(pos);
        let rest = src.trim_start_matches([' ', '\t']);
        if rest.is_empty() || rest.starts_with(['\r', '\n']) {
            pos + BytePos((src.len() - rest.len()) as u32)
        } else {
            pos
        }
    }

    /// Returns the position of the `\n` if a CRLF line break is at `pos`. Otherwise, returns `pos`.
    ///
    /// A directive that disables the line which the break ends includes the `\r`.
    fn skip_carriage_return(&self, pos: BytePos) -> BytePos {
        if self.char_at(pos) == Some('\r') { pos + BytePos(1) } else { pos }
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

    /// Returns whether the span holds nothing but whitespace, comments and separators.
    fn has_no_code(&self, span: Span) -> bool {
        self.snippet(span).is_some_and(|snip| {
            Cursor::new(snip).all(|token| {
                matches!(
                    token.kind,
                    RawTokenKind::Whitespace
                        | RawTokenKind::LineComment { .. }
                        | RawTokenKind::BlockComment { .. }
                        | RawTokenKind::Semi
                        | RawTokenKind::Comma
                )
            })
        })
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
        let Some(snip) = self.snippet(span) else {
            panic!("failed to print {span:?}: invalid source span")
        };
        let mut text = self.trim_enabled_lines(snip, span.lo());
        if matches!(self.config.style, IndentStyle::Tab) {
            // The spaces behind code on the same line are not an indent.
            let gap = if self.starts_source_line(span.lo()) {
                0
            } else {
                text.len() - text.trim_start_matches([' ', '\t']).len()
            };
            let rest = text.split_off(gap);
            text.push_str(&snippet_with_tabs(&rest, self.config.tab_width));
        }
        let continues_copy = self.copied.is_some_and(|copied| {
            (copied.lo()..=copied.hi()).contains(&span.lo())
                // The `\r` of a CRLF line break is not copied with the line after it.
                || copied.hi() + BytePos(1) == span.lo() && self.char_at(copied.hi()) == Some('\r')
        });
        if let Some(line_break) = text.find('\n') {
            // The length of the lines after the first one must not wrap what is printed before.
            let rest = text.split_off(line_break);
            if !text.is_empty() {
                self.word(text);
            } else if !continues_copy {
                self.s.trim_trailing_space();
            }
            self.neverbreak();
            self.word(rest);
        } else if !text.is_empty() {
            // An empty word would indent the line.
            self.word(text);
        }
        let span = span.with_hi(self.skip_trailing_spaces(span.hi()));
        self.copied = Some(match self.copied {
            Some(copied) if continues_copy => copied.to(span),
            _ => span,
        });
        // Drop comments that are included in the span.
        while let Some(cmnt) = self.peek_comment() {
            if cmnt.pos() >= span.hi() {
                break;
            }
            let _ = self.next_comment().unwrap();
        }
        // Update cursor. Nothing is left to copy behind a disabled line, except the `\r` of a CRLF
        // line break.
        let hi = span.hi();
        let lf = self.skip_carriage_return(hi);
        self.cursor.advance_to(hi, !self.is_disabled_at(lf));
    }

    /// Removes the spaces at the ends of the enabled lines from the source that starts at `lo`.
    fn trim_enabled_lines(&self, snip: &str, mut lo: BytePos) -> String {
        let mut text = String::with_capacity(snip.len());
        for line in snip.split_inclusive('\n') {
            let content = line.trim_end_matches(['\r', '\n']);
            let code = content.trim_end_matches([' ', '\t']);
            let code_hi = lo + BytePos(code.len() as u32);
            let trims = code.len() < content.len()
                && content.len() < line.len()
                && !self.is_disabled_at(code_hi);
            text.push_str(if trims { code } else { content });
            text.push_str(&line[content.len()..]);
            lo += BytePos(line.len() as u32);
        }
        text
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
        let mut cursor_span = self.uncopied_span(span.hi());
        // The start of the span is printed already if a copy ends inside. Otherwise, the cursor is
        // past it because of code or comments that are printed before the source in front of them.
        let is_exact = self.cursor.pos <= span.lo()
            || self.cursor.pos <= span.hi()
                && self.copied.is_some_and(|copied| copied.contains(span.with_hi(self.cursor.pos)));
        if is_exact && self.inline_config.is_disabled(cursor_span) {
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
            // The copy skips the comments before it, such as the directive that disables it.
            if self.peek_comment_before(span.lo()).is_some() {
                self.print_comments(
                    span.lo(),
                    CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                );
                return self.print_span_if_disabled(span);
            }
            self.print_span_cold(span);
            return true;
        }
        false
    }

    /// Prints the span as-is, although only a part of it may be disabled.
    fn copy_span(&mut self, mut span: Span) {
        if self.copied.is_some_and(|copied| copied.contains(span.with_hi(span.lo() + BytePos(1)))) {
            span = span.with_lo(self.cursor.pos);
        } else if self.cursor.pos < span.lo() && self.is_bol_after_verbatim_break() {
            // A line started by a copy gets no indent, so copy the disabled one.
            let _ = self.print_span_if_disabled(self.cursor.span(span.lo()));
        }
        // The length of the copied source must not wrap what is printed before it.
        self.neverbreak();
        self.print_span_cold(span);
        self.cursor.pos = self.skip_trailing_spaces(span.hi());
    }

    /// Returns `true` if any part of the span is disabled and the whole span has been printed
    /// as-is.
    ///
    /// Formatting the other part would move comments and line breaks, and with them the lines that
    /// a directive disables.
    #[must_use]
    fn print_span_if_partially_disabled(&mut self, span: Span) -> bool {
        if !self.inline_config.is_partially_disabled(span) {
            return false;
        }
        if !self.print_span_if_disabled(span) {
            // An exact cursor means that the source before the span is still to be copied.
            if !self.cursor.enabled && self.cursor.pos < span.lo() {
                let _ = self.print_span_if_disabled(self.cursor.span(span.lo()));
            }
            self.copy_span(span);
        }
        true
    }

    /// Returns `true` if the span is disabled, or if a directive splits its code, and the whole
    /// span has been printed as-is.
    ///
    /// Items of a list that are disabled on lines of their own leave the rest of it formatted.
    #[must_use]
    fn print_span_if_split(&mut self, span: Span) -> bool {
        if self.is_split_by_directive(span) {
            self.print_span_if_partially_disabled(span)
        } else {
            self.print_span_if_disabled(span)
        }
    }

    /// Returns whether a disabled line starts or ends inside the span, other than at an item of a
    /// list: before its first token or after its last one or its comma, and not inside a comment.
    ///
    /// Outside of that list, the disabled line must not have an operator or an index either, as it
    /// can break there.
    fn is_split_by_directive(&self, span: Span) -> bool {
        if !self.inline_config.is_partially_disabled(span) {
            return false;
        }
        let Some(snip) = self.snippet(span) else { return false };
        let (trivia, tokens) = Cursor::new(snip)
            .with_position()
            .map(|(pos, token)| {
                let lo = span.lo() + BytePos(pos as u32);
                (token.kind, Span::new(lo, lo + BytePos(token.len)))
            })
            .partition::<Vec<_>, _>(|(kind, _)| kind.is_trivial());
        // A comment of several lines can't be split either.
        if trivia.iter().any(|&(kind, token_span)| {
            matches!(kind, RawTokenKind::BlockComment { .. })
                && self.inline_config.is_partially_disabled(token_span)
                && !self.inline_config.is_disabled(token_span)
        }) {
            return true;
        }
        // Whether each open delimiter is the one of an index or a type, which is not a list.
        let mut indexes = Vec::new();
        // Whether the disabled line has an operator outside of the delimiters, and in the current
        // item of each open one.
        let mut operators = vec![false];
        // The number of open delimiters at the start of the disabled line.
        let mut line_depth = 0;
        for (i, &(kind, token_span)) in tokens.iter().enumerate() {
            let is_disabled = self.inline_config.is_disabled(token_span);
            let prev = i.checked_sub(1).map(|i| tokens[i]);
            if is_disabled && prev.is_some_and(|(prev_kind, _)| is_omitted_item(prev_kind, kind)) {
                return true;
            }
            if let Some((prev_kind, prev_span)) = prev
                && !self.inline_config.is_disabled(prev_span.to(token_span))
                && (is_disabled || self.inline_config.is_disabled(prev_span))
            {
                if !is_beside_item(prev_kind, kind)
                    || indexes.contains(&true)
                    || operators[..indexes.len()].contains(&true)
                {
                    return true;
                }
                operators.fill(false);
                line_depth = indexes.len();
            }
            let is_index = prev.is_some_and(|(prev_kind, prev_span)| match kind {
                RawTokenKind::OpenDelim(token::Delimiter::Bracket) => match prev_kind {
                    RawTokenKind::Ident => self.snippet(prev_span) != Some("return"),
                    _ => matches!(prev_kind, RawTokenKind::CloseDelim(_)),
                },
                RawTokenKind::OpenDelim(_) => self.snippet(prev_span) == Some("type"),
                _ => false,
            });
            // The name of an argument, which has a colon behind it, starts an item.
            let is_operator = is_operator(kind)
                && !(kind == RawTokenKind::Colon && i > 1 && starts_item(tokens[i - 2].0));
            if is_disabled && (is_index || is_operator) && indexes.len() < line_depth {
                return true;
            }
            match kind {
                RawTokenKind::OpenDelim(_) => {
                    indexes.push(is_index);
                    operators.push(false);
                }
                RawTokenKind::CloseDelim(_) => {
                    indexes.pop();
                    operators.pop();
                }
                RawTokenKind::Comma => operators[indexes.len()] = false,
                _ => operators[indexes.len()] |= is_disabled && is_operator,
            }
        }
        false
    }

    /// Copies the whitespace before the code at `hi`, which follows the code that ends at `lo`, as
    /// far as it is disabled. For a disabled line, that starts with the line break before it.
    ///
    /// Returns `false` if the code needs a separator, as that whitespace is not disabled.
    fn print_disabled_gap(&mut self, lo: BytePos, hi: BytePos) -> bool {
        if lo <= hi && lo.max(self.cursor.pos) >= hi && self.is_glued_on_disabled_line(hi) {
            self.cursor.advance_to(hi, false);
            return true;
        }
        let Some(gap) = self.disabled_gap(lo, hi) else { return false };
        self.cursor.advance_to(gap.lo(), true);
        self.print_span_if_disabled(self.cursor.span(hi))
    }

    /// Returns the whitespace that [`Self::print_disabled_gap`] copies.
    fn disabled_gap(&self, lo: BytePos, hi: BytePos) -> Option<Span> {
        let lo = lo.max(self.cursor.pos).min(hi);
        let line_break = self
            .snippet(Span::new(lo, hi))
            .and_then(|snip| snip.rfind('\n'))
            .map_or(hi, |pos| lo + BytePos(pos as u32));
        [lo, line_break].into_iter().map(|lo| Span::new(lo, hi)).find(|&gap| {
            gap.lo() < hi
                && self.inline_config.is_disabled(gap)
                && self.snippet(gap).is_some_and(|snip| snip.trim().is_empty())
                && self.peek_comment_before(gap.lo()).is_none()
        })
    }

    /// Copies the space between the code that ends at `pos` and other code on the same disabled
    /// line, so that the line stays as it is.
    fn print_gap_on_disabled_line(&mut self, pos: BytePos) -> bool {
        let src = self.src_from(pos);
        let next = src.trim_start_matches([' ', '\t']);
        if next.is_empty()
            || next.starts_with(['\r', '\n'])
            || next.starts_with('/') && self.peek_comment().is_none_or(|c| !c.style.is_mixed())
        {
            return false;
        }
        self.print_disabled_gap(pos, pos + BytePos((src.len() - next.len()) as u32))
    }

    /// Copies the spaces between the previous code on a disabled line and the token at `pos`, so
    /// that the line stays as it is.
    fn print_disabled_spaces(&mut self, pos: BytePos) -> bool {
        let before = &self.file.src[..(pos.0 - self.file.start_pos.0) as usize];
        let code = before.trim_end_matches([' ', '\t']);
        let lo = pos - BytePos((before.len() - code.len()) as u32);
        self.cursor.pos <= lo
            && !code.ends_with('\n')
            && !self.is_after_space()
            && self.print_disabled_gap(lo, pos)
    }

    /// Copies the disabled source between what is printed and the token at `pos`: the spaces on its
    /// line, or all from the cursor if that line is not started yet.
    fn print_disabled_source_before(&mut self, pos: BytePos) -> bool {
        // A disabled cursor is at source that is still to be copied, such as a blank line.
        self.cursor.pos < pos
            && (self.is_bol_after_verbatim_break()
                || !self.cursor.enabled && self.is_bol_or_only_ind())
            && self.print_span_if_disabled(self.cursor.span(pos))
            || self.print_disabled_spaces(pos)
    }

    /// Returns `true` if the source character at `pos` is disabled.
    fn is_disabled_at(&self, pos: BytePos) -> bool {
        self.inline_config.is_disabled(Span::new(pos, pos + BytePos(1)))
    }

    /// Returns `true` if there is no space between the source at `pos` and the code before it on
    /// the same disabled line.
    fn is_glued_on_disabled_line(&self, pos: BytePos) -> bool {
        // The cursor may already be past the end of the file.
        let Some((before, after)) =
            self.file.src.split_at_checked((pos.0 - self.file.start_pos.0) as usize)
        else {
            return false;
        };
        before.ends_with(|c: char| !c.is_whitespace())
            && after.starts_with(|c: char| !c.is_whitespace())
            && self.inline_config.is_disabled(Span::new(pos - BytePos(1), pos + BytePos(1)))
    }

    /// Returns `true` if the last verbatim copy ends with its source line and the next code is at
    /// `pos`, and so must not join that line.
    fn is_behind_copied_line(&self, pos: BytePos) -> bool {
        let cursor = self.cursor.pos;
        self.copied.is_some_and(|copied| copied.hi() == cursor)
            && cursor < pos
            && self.is_disabled_at(cursor - BytePos(1))
            && self
                .snippet(self.cursor.span(pos))
                .is_some_and(|gap| gap.contains('\n') && gap.trim().is_empty())
    }

    /// Returns `true` if the source between a verbatim copy and `hi` is disabled, too, and so is
    /// still to be copied.
    fn continues_disabled_region(&self, hi: BytePos) -> bool {
        !self.cursor.enabled
            && self.cursor.pos <= hi
            && self.inline_config.is_disabled(self.uncopied_span(hi))
    }

    /// Returns the source between the cursor and `hi`. If it starts with the line break before a
    /// disabled line, that is without the `\r`, which belongs to the line before.
    fn uncopied_span(&self, hi: BytePos) -> Span {
        let span = self.cursor.span(hi);
        let after_cr = span.lo() + BytePos(1);
        if self.is_at_crlf() && after_cr < span.hi() && !self.inline_config.is_disabled(span) {
            span.with_lo(after_cr)
        } else {
            span
        }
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
        self.cursor.pos = self.skip_trailing_spaces(self.cursor.pos);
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
        if self.copied.is_some_and(|copied| copied.contains(token)) {
            return;
        }
        if self.print_disabled_source_before(pos) {
            w = w.trim_start();
        }
        let hi = self.skip_trailing_spaces(token.hi());
        // Whether the token ends its line and the next line is disabled. A disabled line starts
        // after the `\n` of a CRLF line break, so the `\r` before it is not disabled.
        let lf = self.skip_carriage_return(hi);
        let before_disabled_line = self.char_at(lf) == Some('\n') && self.is_disabled_at(lf);
        // An enabled token that ends its line before a disabled one leaves the cursor before it,
        // so that the line break is copied with the disabled line instead of being consumed by
        // the separator that follows.
        if before_disabled_line && !self.is_disabled_at(token.hi() - BytePos(1)) {
            self.cursor.advance_to(lf, false);
            self.word(w.trim_end());
            return;
        }
        // The rest of a disabled line is copied from the cursor.
        if matches!(w, "{" | "}" | ";")
            && self.char_at(lf) != Some('\n')
            && self.inline_config.is_disabled(Span::new(hi - BytePos(1), hi + BytePos(1)))
        {
            self.cursor.advance_to(hi, false);
            self.word(w.trim_end());
            return;
        }
        self.cursor.advance_to(hi, true);
        if self.cursor.pos == hi && w.ends_with(' ') && matches!(self.char_at(hi), Some(' ' | '\t'))
        {
            self.cursor.advance(1);
        } else if before_disabled_line && !self.src_from(hi).trim_start().starts_with('/') {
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
        self.cursor.pos = self.skip_trailing_spaces(self.cursor.pos);
        // Code at the cursor is not copied in place of a separator that the source does not have.
        let src = self.src_from(self.cursor.pos);
        if src.starts_with(char::is_whitespace) {
            let spaces = src.len() - src.trim_start_matches([' ', '\t']).len();
            let len = if self.is_at_crlf() { 2 } else { spaces.max(1) };
            if self.handle_span(self.cursor.span(self.cursor.pos + len as u32), true) {
                return;
            }
        } else if self.is_glued_on_disabled_line(self.cursor.pos) {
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

    /// Prints a pair of parentheses, whose list spans `pos_lo` to `pos_hi`, around what `f` prints.
    fn print_inside_parens<F>(&mut self, pos_lo: BytePos, pos_hi: BytePos, f: F)
    where
        F: FnOnce(&mut Self),
    {
        if self.char_at(pos_lo) == Some('(') {
            self.print_delimiter_at(pos_lo, "(");
        } else {
            self.print_word("(");
        }
        f(self);
        self.print_closing_delimiter(pos_hi, ")");
    }

    /// Prints the delimiter at `pos`, or copies it if it is disabled.
    ///
    /// The rest of a disabled line is copied from the cursor, which only a copy leaves exact.
    fn print_delimiter_at(&mut self, pos: BytePos, delimiter: &'static str) {
        if self.print_span_if_disabled(Span::new(pos, pos + BytePos(1))) {
            return;
        }
        if self.cursor.pos > pos {
            self.word(delimiter);
        } else {
            self.cursor.advance_to(pos, self.cursor.enabled);
            self.print_word(delimiter);
        }
    }

    /// Prints the closing delimiter of a list that ends at `pos_hi`.
    fn print_closing_delimiter(&mut self, pos_hi: BytePos, delimiter: &'static str) {
        let pos = pos_hi - BytePos(1);
        let span = Span::new(pos, pos_hi);
        if self.copied.is_some_and(|copied| copied.contains(span)) {
            return;
        }
        if self.cursor.pos < pos_hi {
            self.print_disabled_spaces(pos);
            self.print_delimiter_at(pos, delimiter);
            return;
        }
        // The list moved the cursor past it. The source after a disabled one is still to be copied.
        self.word(delimiter);
        if self.inline_config.is_disabled(span)
            && self
                .snippet(Span::new(pos_hi, self.cursor.pos))
                .is_some_and(|snip| snip.trim().is_empty())
        {
            self.cursor.pos = pos_hi;
            self.cursor.enabled = false;
        }
    }

    /// Account for brace spacing, ignoring literal and comment text. Also returns the length of the
    /// line without a line comment at its end.
    fn brace_spacing_delta(
        &self,
        line: &str,
        in_block_comment: &mut bool,
        quote: &mut Option<u8>,
    ) -> (isize, usize) {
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
                b'/' if bytes.get(i + 1) == Some(&b'/') => return (delta, i),
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    *in_block_comment = true;
                    i += 2;
                }
                delimiter @ (b'\'' | b'"') => {
                    *quote = Some(delimiter);
                    i += 1;
                }
                b'{' | b'}' => {
                    // The estimate does not count the space between a brace and a comment.
                    let (inner, is_beside_comment) = if bytes[i] == b'{' {
                        (bytes.get(i + 1), starts_with_comment(line[i + 1..].trim_start()))
                    } else {
                        let inner = i.checked_sub(1).and_then(|j| bytes.get(j));
                        (inner, line[..i].trim_end().ends_with("*/"))
                    };
                    if let Some(&inner) = inner
                        && !matches!(inner, b'{' | b'}')
                    {
                        let is_space = matches!(inner, b' ' | b'\t') && !is_beside_comment;
                        delta += match (is_space, self.config.bracket_spacing) {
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
        (delta, bytes.len())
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

    /// Records the types in expressions that the printer respells. `estimate_size` gets a span
    /// and no parsed type, so it measures these types by their position.
    fn record_expr_int_types<'ast>(&mut self, source_unit: &'ast ast::SourceUnit<'ast>) {
        let mut visitor = ExprIntTypes { state: self, types: Vec::new() };
        let _ = visitor.visit_source_unit(source_unit);
        let mut types = visitor.types;
        types.sort_unstable_by_key(|&(pos, _)| pos);
        self.expr_int_types = types;
    }

    /// Records where comments break the list they are in. `breaks_line` gets no parsed expression,
    /// so it looks them up by their position.
    fn record_breaking_gaps<'ast>(&mut self, source_unit: &'ast ast::SourceUnit<'ast>) {
        let mut visitor = BreakingGaps { state: self, gaps: Vec::new() };
        let _ = visitor.visit_source_unit(source_unit);
        let mut gaps = visitor.gaps;
        gaps.sort_unstable_by_key(|gap| gap.lo());
        self.breaking_gaps = gaps;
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
            // `prev` is the previous line, or only the end of a comment that ends it.
            let (mut size, mut prev, mut prev_needs_space) = (0, "", false);
            // The last code before the current position, without the comments behind it.
            let mut prev_code = "";
            let (mut in_block_comment, mut quote) = (false, None);
            let (mut is_ternary, mut has_broken_delimiters) = (false, false);

            for line in snip.lines() {
                let line = line.trim();
                // A blank line must not consume or reset the separator owed by the previous line.
                if line.is_empty() {
                    continue;
                }

                let is_comment = !in_block_comment && starts_with_comment(line);
                if prev_needs_space
                    || (is_comment || prev == "*/")
                        && has_space_beside_comment(prev, line)
                        && !are_comments_moved(prev_code, line, is_ternary)
                {
                    size += 1;
                } else if !prev.is_empty()
                    && let Some(char) = line.chars().next()
                {
                    // A line break or a space are required if this line:
                    // - starts with an operator.
                    // - starts with one of the ternary operators
                    // - starts with a brace and fmt config forces bracket spacing.
                    match char {
                        '/' if is_comment => (),
                        '&' | '|' | '=' | '>' | '<' | '+' | '-' | '*' | '/' | '%' | '^' | '?' => {
                            size += 1
                        }
                        // The colon of a slice or a named argument has no space before it.
                        ':' if is_ternary => size += 1,
                        '}' if self.config.bracket_spacing => size += 1,
                        '!' if line.starts_with("!=") => size += 1,
                        _ => (),
                    }
                }
                is_ternary |= line.contains('?');
                has_broken_delimiters |= line.starts_with([')', ']']) || line.ends_with(['(', '[']);

                // Comments count with the spaces that are printed beside them, as they can move to
                // another line or behind a comma.
                let mut in_comment = in_block_comment;
                let (brace_delta, code_len) =
                    self.brace_spacing_delta(line, &mut in_block_comment, &mut quote);
                let (code, line_comment) = line.split_at(code_len);
                let mut search = code.trim_end();
                size += line_comment.len();
                size += usize::from(has_space_beside_comment(search, line_comment));
                while let Some((text, rest)) =
                    search.split_once(if in_comment { "*/" } else { "/*" })
                {
                    if in_comment {
                        search = rest.trim_start();
                        size += text.len() + 2;
                        size += usize::from(
                            has_space_beside_comment("*/", search)
                                && !are_comments_moved(prev_code, search, is_ternary),
                        );
                    } else {
                        let text = text.trim_end();
                        search = rest;
                        size += text.len() + 2;
                        size += usize::from(has_space_beside_comment(text, "/*"));
                        if !text.is_empty() {
                            prev_code = text;
                        }
                    }
                    in_comment = !in_comment;
                }
                if !in_comment && !search.is_empty() {
                    prev_code = search;
                }
                size = (size + search.len()).saturating_add_signed(brace_delta);

                // Next line requires a line break if this one:
                // - ends with a brace and fmt config forces bracket spacing.
                // - ends with ',' a line break or a space are required.
                // - ends with ';' a line break is required.
                // - ends with an operator, mirroring lines that start with one.
                let ends_with_comment = !line_comment.is_empty() || line.ends_with("*/");
                prev = if ends_with_comment { "*/" } else { line };
                prev_needs_space = match line.chars().next_back() {
                    _ if ends_with_comment => false,
                    Some('{') => self.config.bracket_spacing,
                    Some(
                        ',' | ';' | '&' | '|' | '=' | '>' | '<' | '+' | '-' | '*' | '/' | '%' | '^'
                        | '?' | ':',
                    ) => true,
                    _ => false,
                };
            }
            // With bracket spacing, broken delimiters count as padded. Only one pair does, as the
            // ones inside of it mostly fit on a line once it is broken.
            if self.config.bracket_spacing && !normalize_delimiters && has_broken_delimiters {
                size += 2;
            }
            let first = self.expr_int_types.partition_point(|&(pos, _)| pos < span.lo());
            let int_types = self.expr_int_types[first..]
                .iter()
                .take_while(|&&(pos, _)| pos < span.hi())
                .map(|&(_, delta)| delta)
                .sum();
            return size.saturating_add_signed(int_types);
        }

        span.to_range().len()
    }

    fn same_source_line(&self, a: BytePos, b: BytePos) -> bool {
        self.source_line(a) == self.source_line(b)
    }

    /// Checks if the code at `pos` is the first on its source line.
    fn starts_source_line(&self, pos: BytePos) -> bool {
        let before = &self.file.src[..(pos.0 - self.file.start_pos.0) as usize];
        let before = before.trim_end_matches([' ', '\t']);
        before.is_empty() || before.ends_with('\n')
    }
}

/// Comment-related methods.
impl<'sess> State<'sess, '_> {
    /// Returns `None` if the span is disabled and has been printed as-is.
    #[must_use]
    fn handle_comment(
        &mut self,
        cmnt: Comment,
        skip_break: bool,
        offset: isize,
    ) -> Option<Comment> {
        // A disabled comment that does not continue the previous disabled region (e.g. a
        // `disable-next-line` right after a `disable-line`) must be laid out like the enabled case.
        if !self.continues_disabled_region(cmnt.span.hi()) {
            if self.inline_config.is_disabled(cmnt.span) {
                if cmnt.style.is_blank() {
                    // The code after a blank line is copied with the line break that ends it.
                    self.cursor.advance_to(cmnt.span.hi(), false);
                    let is_bol = self.is_bol_or_only_ind();
                    if is_bol && skip_break {
                        self.cursor_next_line();
                    } else if !is_bol && !skip_break {
                        self.hardbreak();
                    }
                    return None;
                }
                // The comment is copied verbatim below, which appends it to whatever was printed
                // last. An isolated comment had a line of its own in the source, and a mixed one
                // may have started its line, so give it that line back rather than gluing it to the
                // previous statement. Anything printed after a `//` comment also needs a new line,
                // or it becomes part of that comment.
                let after_line_comment = matches!(self.last_token(), Some(Token::String(s))
                    if s.lines().last().is_some_and(|l| l.trim_start().starts_with("//")));
                if cmnt.style.is_isolated()
                    || after_line_comment
                    || cmnt.style.is_mixed() && self.starts_source_line(cmnt.pos())
                {
                    if !self.is_bol_or_only_ind() {
                        self.s.trim_trailing_space();
                    }
                    CommentConfig::default()
                        .offset(offset)
                        .hardbreak_if_not_bol(self.is_bol_or_only_ind(), &mut self.s);
                } else if self.is_glued_on_disabled_line(cmnt.pos()) {
                    self.s.trim_trailing_space();
                } else if !self.is_after_space()
                    && !self.print_disabled_spaces(cmnt.pos())
                    && cmnt.style.is_trailing()
                {
                    self.nbsp();
                }
                self.print_span_cold(cmnt.span);
                if !skip_break && (cmnt.style.is_isolated() || cmnt.style.is_trailing()) {
                    // The line break is not next in the source if code behind the comment was
                    // printed before it.
                    if self.cursor.pos == cmnt.span.hi() {
                        self.print_sep(Separator::Hardbreak);
                    } else {
                        self.hardbreak();
                    }
                }
                return None;
            }
        } else if cmnt.style.is_blank()
            && self.is_at_crlf()
            && self.cursor.pos + BytePos(1) == cmnt.span.hi()
        {
            // The code after the blank line is copied with the whole line break that ends it.
            return None;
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
        let mut previous_hi = None;
        let mut starts_line = false;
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

            let skip_blank = match config.skip_blanks {
                Some(Skip::All | Skip::Trailing) => true,
                Some(Skip::Leading { resettable: true }) => is_leading,
                Some(Skip::Leading { resettable: false }) => last_style.is_none(),
                None => false,
            };

            // The previous comment ended its line without the offset, as code may follow it.
            if !cmnt.style.is_blank()
                && last_style.is_some_and(|s| s.ends_line())
                && self.is_beginning_of_line()
            {
                self.break_offset_if_not_bol(SIZE_INFINITY as usize, config.offset, false);
            }

            // Handle disabled comments
            let Some(mut cmnt) = self.handle_comment(
                cmnt,
                match style_cache {
                    CommentStyle::Isolated => config.iso_no_break,
                    CommentStyle::BlankLine => skip_blank,
                    CommentStyle::Trailing | CommentStyle::Mixed => config.trailing_no_break,
                },
                config.offset,
            ) else {
                last_style = Some(style_cache);
                continue;
            };

            if cmnt.style.is_blank() {
                if skip_blank {
                    if matches!(config.skip_blanks, Some(Skip::Trailing)) {
                        buffered_blank = Some(cmnt);
                    }
                    continue;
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
                self.break_offset_if_not_bol(SIZE_INFINITY as usize, config.offset, false);
            }

            // A comment that follows another one on its source line is not on a line of its own,
            // even without code before it, so it trails the previous comment. Splitting them would
            // take a run per comment, as it changes the style of the one before.
            // A `disable-line` directive would disable other code if it followed code on its line.
            let continues_line = previous_hi
                .is_some_and(|hi| self.source_line(hi) == self.source_line(cmnt.span.lo()));
            if !continues_line {
                starts_line = cmnt.style.is_isolated() || self.is_bol_or_only_ind();
            } else if cmnt.style.is_isolated()
                && !self.is_bol_or_only_ind()
                && (starts_line || !is_disable_line(&cmnt))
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
            }

            last_style = Some(cmnt.style);
            previous_mixed_at_bol = cmnt.style.is_mixed() && self.is_bol_or_only_ind();
            // Block doc comments are printed on lines of their own.
            previous_hi = (!cmnt.is_doc || self.config.docs_style == DocCommentStyle::Line)
                .then_some(cmnt.span.hi());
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

        // Preserve leading whitespaces (right after the prefix) as nbsps. A break before the first
        // word would leave an empty comment line behind.
        let line_content = &line[prefix.len()..];
        let content = line_content.trim_start();
        let leading_ws = &line_content[..line_content.len() - content.len()];
        if !leading_ws.is_empty() {
            self.word(if is_doc {
                leading_ws.to_owned()
            } else {
                " ".repeat(leading_ws.chars().count())
            });
        }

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
        // The code behind the comment does not count as a part of its last word.
        self.neverbreak();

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
                // Check if next line has the same prefix and is not empty.
                if let Some(next_content) = lines[i + 1].strip_prefix(prefix).map(str::trim_start)
                    && !next_content.is_empty()
                {
                    // Keep each NatSpec tag on its own doc-comment line. Merging a wrapped
                    // `@dev`/`@param` line with the following tag changes the tag boundary.
                    if next_content.starts_with('@') {
                        result.push(Cow::Borrowed(current_line.as_str()));
                        i += 1;
                        continue;
                    }

                    // Only merge if the current line doesn't fit within available width and leaves
                    // a rest on the next line. A single long word, like a URL, does not.
                    if estimate_line_width(current_line, self.config.tab_width) > self.space_left()
                        && current_line[prefix.len()..].trim().contains(char::is_whitespace)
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

    /// Removes the indentation that the continuation lines of a wrapped comment behind code share,
    /// and returns the offset to print them with.
    ///
    /// The comment can start to the left of these lines, and their indentation would then grow with
    /// each run.
    fn dedent_wrapped_comment(&self, cmnt: &mut Comment) -> isize {
        if cmnt.is_doc || cmnt.kind == ast::CommentKind::Line {
            return 0;
        }
        let indent = |line: &String| line.len() - line.trim_start_matches(' ').len();
        let lines = cmnt.lines.iter().skip(1).filter(|line| !line.is_empty());
        let shared = lines.map(indent).min().unwrap_or_default();
        for line in cmnt.lines.iter_mut().skip(1).filter(|line| !line.is_empty()) {
            line.drain(..shared);
        }
        self.ind
    }

    /// Moves the cursor over the space behind a comment that ends at `hi`, unless code behind the
    /// comment was printed before it.
    fn skip_space_behind_comment(&mut self, hi: BytePos) {
        if self.cursor.pos == hi {
            self.cursor.advance(1);
        }
    }

    fn print_comment(&mut self, mut cmnt: Comment, mut config: CommentConfig) {
        // A directive that disables only some lines of the comment must not move them, so the
        // comment is copied as a whole.
        let is_cut = self.inline_config.is_partially_disabled(cmnt.span);
        let keeps_gap = is_cut
            && (!self.cursor.enabled && self.cursor.pos == cmnt.pos()
                || self.is_glued_on_disabled_line(cmnt.pos())
                || self.print_disabled_source_before(cmnt.pos()));
        let cmnt_hi = cmnt.span.hi();
        self.cursor.advance_to(cmnt_hi, true);

        let preserve = self.preserve_doc_comment(&cmnt);
        let mut wrap_comments = self.config.wrap_comments && !preserve && !is_directive(&cmnt);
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
                let Some(mut prefix) = cmnt.prefix() else { return };
                let never_break = self.last_token_is_neverbreak();
                let starts_line = self.is_bol_or_only_ind()
                    || self.last_token_is_break() && !(never_break && config.mixed_prev_space);
                // The code before the comment may have left a space for what follows it, which a
                // line break would leave behind. So keep a single line on the line of the code.
                let mut after_nbsp = !keeps_gap && self.is_after_nbsp();
                if after_nbsp && cmnt.lines.len() > 1 && !config.mixed_no_break_prev {
                    self.s.trim_trailing_space();
                    config = config.mixed_prev_space();
                    after_nbsp = false;
                }
                // A comment that does not fit there starts a line before it is wrapped.
                let is_boxed = after_nbsp
                    && wrap_comments
                    && !is_cut
                    && !config.mixed_no_break_prev
                    && cmnt.kind == ast::CommentKind::Block;
                if is_boxed {
                    self.s.trim_trailing_space();
                    self.cbox(0);
                    self.space();
                }
                let no_break = never_break || config.mixed_no_break_prev || glue;
                if cmnt.kind == ast::CommentKind::Line && !self.is_bol_or_only_ind() {
                    // A block doc comment converted to `///` after code starts its own line, or it
                    // would be trailing and move on the next run.
                    self.s.trim_trailing_space();
                    config.hardbreak(&mut self.s);
                } else if !self.is_bol_or_only_ind() && !keeps_gap {
                    if (no_break || after_nbsp)
                        && !starts_line
                        && (config.mixed_ends_line || self.breaks_line(&cmnt))
                    {
                        self.neverbreak(); // the line breaks at the comment, not before it
                    }
                    match (no_break, config.mixed_prev_space) {
                        _ if after_nbsp => (),
                        (false, true) => config.space(&mut self.s),
                        (false, false) => config.zerobreak(&mut self.s),
                        (true, true) => self.nbsp(),
                        (true, false) => (),
                    };
                }
                if is_cut {
                    self.print_span(cmnt.span);
                    if !self.cursor.enabled {
                        // The code behind the comment is copied with the space before it.
                        return;
                    }
                } else if wrap_comments {
                    // Merge and wrap comments
                    let offset = if starts_line {
                        self.ibox(config.offset);
                        0
                    } else if is_boxed
                        || cmnt.lines.len() > 1 && !no_break && self.s.is_in_consistent_box()
                    {
                        config.offset // the comment does not stay behind the code
                    } else {
                        self.dedent_wrapped_comment(&mut cmnt)
                    };
                    let merged_lines = self.merge_comment_lines(&cmnt.lines, prefix);
                    for (pos, line) in merged_lines.into_iter().delimited() {
                        self.print_wrapped_line(&line, prefix, offset, cmnt.is_doc);
                        if prefix == "/**" {
                            prefix = " * ";
                        }
                        if !pos.is_last {
                            self.break_offset(SIZE_INFINITY as usize, offset);
                        }
                    }
                    if starts_line {
                        self.end();
                    }
                    if is_boxed {
                        self.end();
                        self.neverbreak(); // the box is measured without the code behind it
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
                    self.skip_space_behind_comment(cmnt_hi);
                } else if glue && (config.mixed_post_nbsp || !config.mixed_no_break_post) {
                    // A space that never breaks, but is dropped when a later break ends the line.
                    self.s.scan_break(BreakToken {
                        blank_space: 1,
                        never_break: true,
                        ..Default::default()
                    });
                    self.skip_space_behind_comment(cmnt_hi);
                } else if config.mixed_post_nbsp {
                    if config.mixed_post_glued {
                        self.nbsp();
                    } else {
                        config.nbsp_or_space(wrap_comments, &mut self.s);
                    }
                    self.skip_space_behind_comment(cmnt_hi);
                } else if !config.mixed_no_break_post {
                    if after_nbsp {
                        self.nbsp();
                    } else {
                        config.space(&mut self.s);
                    }
                    self.skip_space_behind_comment(cmnt_hi);
                }
            }
            CommentStyle::Isolated => {
                let Some(mut prefix) = cmnt.prefix() else { return };
                if !config.iso_no_break && !keeps_gap {
                    // The code before the comment may have left a space for what follows it.
                    if !self.is_bol_or_only_ind() {
                        self.s.trim_trailing_space();
                    }
                    config.hardbreak_if_not_bol(self.is_bol_or_only_ind(), &mut self.s);
                }

                if is_cut {
                    self.print_span(cmnt.span);
                    if !config.iso_no_break {
                        self.print_sep(Separator::Hardbreak);
                    }
                } else if wrap_comments {
                    // Merge and wrap comments
                    let merged_lines = self.merge_comment_lines(&cmnt.lines, prefix);
                    for (pos, line) in merged_lines.into_iter().delimited() {
                        let hb = |this: &mut Self| {
                            this.hardbreak();
                            if pos.is_last {
                                this.cursor_next_line();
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
                                this.cursor_next_line();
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
                // Stay on the line of the code before the comment.
                if let Some(&Token::Break(token)) = self.last_token_still_buffered()
                    && !Token::Break(token).is_hardbreak()
                {
                    let token = BreakToken { never_break: true, ..token };
                    self.replace_last_token_still_buffered(Token::Break(token));
                }
                let after_space = self.is_after_space();
                self.neverbreak();
                if !self.is_bol_or_only_ind() && !after_space && !keeps_gap {
                    self.nbsp();
                }

                if is_cut {
                    self.print_span(cmnt.span);
                } else if !wrap_comments && cmnt.lines.len() == 1 {
                    self.word(cmnt.lines.pop().unwrap());
                } else if wrap_comments {
                    config.offset = self.dedent_wrapped_comment(&mut cmnt);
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
                    self.cursor_next_line();
                }

                config.hardbreak(&mut self.s);
                self.cursor_next_line();
                self.cursor_skip_blank_lines();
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

    /// Drops the blank lines up to the given position or the next comment.
    fn skip_blank_lines(&mut self, pos: BytePos) {
        while self.peek_comment().is_some_and(|cmnt| cmnt.style.is_blank() && cmnt.pos() < pos) {
            let _ = self.next_comment();
        }
    }

    /// Drops the blank lines inside the span, as its code is laid out anew. Disabled code is copied
    /// with its blank lines.
    fn drop_blank_lines(&mut self, span: Span) {
        let mut kept = Vec::new();
        while self.peek_comment().is_some_and(|cmnt| cmnt.pos() < span.hi()) {
            let cmnt = self.next_comment().unwrap();
            if !cmnt.style.is_blank() || cmnt.pos() < span.lo() {
                kept.push(cmnt);
            }
        }
        for cmnt in kept.into_iter().rev() {
            self.comments.push_front(cmnt);
        }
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

    /// Returns whether the line breaks at the comment, as no code follows it on its line, it has
    /// several lines, or it is beside the arguments of a call or behind the last item of another
    /// list, which breaks the list.
    fn breaks_line(&self, cmnt: &Comment) -> bool {
        // `docs_style = "line"` keeps a doc comment beside code on its line.
        let has_several_lines = cmnt.lines.len() > 1
            && (self.config.docs_style != DocCommentStyle::Line
                || !self.same_source_line(cmnt.span.lo(), cmnt.span.hi()));
        let next_gap = self.breaking_gaps.partition_point(|gap| gap.hi() <= cmnt.pos());
        let is_in_gap = self.breaking_gaps.get(next_gap).is_some_and(|gap| gap.contains(cmnt.span));
        if cmnt.style.ends_line() || has_several_lines || is_in_gap {
            return true;
        }
        // Skip the other block comments beside this one.
        let pos = (cmnt.pos().0 - self.file.start_pos.0) as usize;
        let mut before = self.file.src[..pos].trim_end();
        while let Some(rest) = before.strip_suffix("*/") {
            before = rest.rfind("/*").map_or("", |start| rest[..start].trim_end());
        }
        let mut after = self.src_from(cmnt.span.hi()).trim_start_matches([' ', '\t', '\r']);
        while let Some((_, rest)) = after.strip_prefix("/*").and_then(|rest| rest.split_once("*/"))
        {
            after = rest.trim_start_matches([' ', '\t', '\r']);
        }
        let ends_line = after.is_empty() || after.starts_with('\n') || after.starts_with("//");
        // An operator only starts a line if its operands do not fit on one.
        let code = after.trim_start();
        let is_operator = code
            .starts_with(['&', '|', '=', '>', '<', '+', '-', '*', '%', '^', '!', '?', ':'])
            || code.strip_prefix('/').is_some_and(|rest| !rest.starts_with(['/', '*']));
        let ends_list = after.starts_with([')', '}']) && !before.ends_with(['(', '{']);
        ends_line && !is_operator || ends_list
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
        self.find_trailing_comment(span_pos, next_pos).map(|(cmnt, _)| cmnt)
    }

    /// Finds the comment that trails the code ending at `span_pos`, with its index in the buffer.
    ///
    /// The comment must start before `next_pos`. Without it, a comment that follows other code on
    /// the same line is skipped, as it trails that code instead.
    fn find_trailing_comment<'b>(
        &'b self,
        span_pos: BytePos,
        next_pos: Option<BytePos>,
    ) -> Option<(&'b Comment, usize)>
    where
        'sess: 'b,
    {
        self.comments.peek_trailing_in_file(self.file, span_pos, next_pos).filter(|(cmnt, _)| {
            let gap = Span::new(span_pos, cmnt.pos());
            next_pos.is_some() || self.has_no_code(gap)
        })
    }

    fn print_trailing_comment_inner(
        &mut self,
        span_pos: BytePos,
        next_pos: Option<BytePos>,
        config: Option<CommentConfig>,
    ) -> bool {
        let mut printed = 0;
        if let Some((_, n)) = self.find_trailing_comment(span_pos, next_pos) {
            let config =
                config.unwrap_or(CommentConfig::skip_ws().mixed_no_break().mixed_prev_space());
            while printed <= n {
                let cmnt = self.comments.next().unwrap();
                if let Some(cmnt) =
                    self.handle_comment(cmnt, config.trailing_no_break, config.offset)
                {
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
        let config = if skip_leading_ws {
            CommentConfig::skip_leading_ws(false)
        } else {
            CommentConfig::default()
        };
        self.print_comments(self.file.end_position(), config);
        // The code or a copied comment before the end may have left its line open.
        if !self.is_bol_or_only_ind() {
            self.hardbreak();
        }
    }

    /// Keeps directive syntax and NatSpec attachment intact across all comment printing paths.
    fn preserve_doc_comment(&self, cmnt: &Comment) -> bool {
        self.directive_doc_groups.iter().any(|span| span.contains(cmnt.span))
    }

    fn directive_doc_groups(
        file: &SourceFile,
        comments: &Comments,
        inline_config: &InlineConfig<()>,
    ) -> Vec<Span> {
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
            // The lines of a group are printed alike, even if a directive disables only some.
            if has_directive || inline_config.is_partially_disabled(span) {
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
    /// Whether the line breaks behind the comment if the box around it breaks. As with trailing
    /// comments, the code before the comment is then measured without it.
    mixed_ends_line: bool,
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

    pub(crate) const fn mixed_ends_line(mut self) -> Self {
        self.mixed_ends_line = true;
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

/// Returns whether an item of a list follows the token.
const fn starts_item(token: RawTokenKind) -> bool {
    matches!(token, RawTokenKind::Comma | RawTokenKind::OpenDelim(_))
}

/// Returns whether an item of a list starts or ends between the tokens.
const fn is_beside_item(prev: RawTokenKind, next: RawTokenKind) -> bool {
    match (prev, next) {
        // Named arguments have two delimiters on both ends.
        (
            RawTokenKind::OpenDelim(token::Delimiter::Parenthesis),
            RawTokenKind::OpenDelim(token::Delimiter::Brace),
        )
        | (
            RawTokenKind::CloseDelim(token::Delimiter::Brace),
            RawTokenKind::CloseDelim(token::Delimiter::Parenthesis),
        ) => false,
        (_, RawTokenKind::CloseDelim(_)) => !starts_item(prev),
        _ => starts_item(prev) && !matches!(next, RawTokenKind::Comma),
    }
}

/// Returns whether an item of a tuple is omitted between the tokens.
const fn is_omitted_item(prev: RawTokenKind, next: RawTokenKind) -> bool {
    match next {
        RawTokenKind::Comma => starts_item(prev),
        RawTokenKind::CloseDelim(_) => matches!(prev, RawTokenKind::Comma),
        _ => false,
    }
}

/// Returns whether the token is an operator, other than an assignment without any.
const fn is_operator(token: RawTokenKind) -> bool {
    !matches!(
        token,
        RawTokenKind::Ident
            | RawTokenKind::Literal { .. }
            | RawTokenKind::Eq
            | RawTokenKind::Walrus
            | RawTokenKind::Dot
            | RawTokenKind::Comma
            | RawTokenKind::Semi
            | RawTokenKind::OpenDelim(_)
            | RawTokenKind::CloseDelim(_)
    )
}

/// Returns whether the source text starts with a comment.
fn starts_with_comment(text: &str) -> bool {
    text.starts_with("/*") || text.starts_with("//")
}

/// Returns whether a space is printed between two parts of a line, if one of them is a comment.
/// The space that `bracket_spacing` adds inside braces is not included.
fn has_space_beside_comment(before: &str, after: &str) -> bool {
    !before.is_empty()
        && !after.is_empty()
        && !before.ends_with(['(', '[', '{'])
        && !after.starts_with([')', ']', '}', ',', ';'])
}

/// Returns whether the comments between two parts of an expression are printed behind the
/// punctuation that starts the second one, like the ones in `f /* c */ ({a /* c */ : b})`.
fn are_comments_moved(before: &str, after: &str, is_ternary: bool) -> bool {
    let is_after_operand =
        before.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | ')' | ']' | '}'));
    after.starts_with(':') && !is_ternary
        || after.starts_with(['(', '[', '{']) && !after.starts_with("[]") && is_after_operand
}

/// Returns `true` if a tool reads the comment as an instruction, which a line break would cut.
fn is_directive(cmnt: &Comment) -> bool {
    cmnt.format_directives().next().is_some()
        || cmnt.lines.first().is_some_and(|line| {
            let text = line.trim_start_matches(['/', '*']).trim_start();
            ["aderyn-", "forge-lint:", "slither-disable-", "solhint-disable", "solhint-enable"]
                .iter()
                .any(|tool| text.starts_with(tool))
        })
}

/// Returns whether a comment has a `disable-line` directive.
fn is_disable_line(cmnt: &Comment) -> bool {
    cmnt.format_directives().any(|item| matches!(item, Ok(InlineConfigItem::DisableLine(()))))
}
