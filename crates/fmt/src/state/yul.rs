#![allow(clippy::too_many_arguments)]

use super::{
    CommentConfig, Separator, State,
    common::{BlockFormat, ListFormat},
};
use foundry_common::iter::IterDelimited;
use solar::{
    interface::BytePos,
    parse::ast::{self, Span, yul},
};

#[rustfmt::skip]
macro_rules! get_span {
    () => { |value| value.span };
    (()) => { |value| value.span() };
}

/// Language-specific pretty printing: Yul.
impl<'ast> State<'_, 'ast> {
    fn print_lit_yul(&mut self, lit: &'ast ast::Lit<'ast>) {
        self.print_lit_inner(lit, true);
    }

    pub(crate) fn print_yul_stmt(&mut self, stmt: &'ast yul::Stmt<'ast>) {
        let yul::Stmt { span, ref kind, .. } = *stmt;
        self.print_comments(span.lo(), CommentConfig::default());
        let is_copied = match kind {
            yul::StmtKind::AssignSingle(..)
            | yul::StmtKind::AssignMulti(..)
            | yul::StmtKind::Expr(_)
            | yul::StmtKind::VarDecl(..) => self.print_span_if_split(span),
            _ => self.print_span_if_disabled(span),
        };
        if is_copied {
            return;
        }

        match kind {
            yul::StmtKind::Block(stmts) => self.print_yul_block(stmts, span, false, 0),
            yul::StmtKind::AssignSingle(path, expr) => {
                if !self.print_span_if_partially_disabled(span.until(expr.span)) {
                    self.print_path(path, false);
                    self.word(" :=");
                    self.neverbreak();
                    if self
                        .print_comments(expr.span.lo(), CommentConfig::skip_ws().mixed_prev_space())
                        .is_none()
                    {
                        self.nbsp();
                    }
                    self.cursor.advance_to(expr.span.lo(), self.cursor.enabled);
                }
                self.print_yul_expr(expr);
            }
            yul::StmtKind::AssignMulti(paths, expr_call) => {
                let copied = self.print_span_if_partially_disabled(span.until(expr_call.span));
                self.s.ibox(if copied { 0 } else { self.ind });
                if !copied {
                    self.print_yul_vars(
                        paths,
                        |state, path| state.print_path(path, false),
                        get_span!(()),
                    );
                    self.word(" :=");
                    self.space();
                }
                self.print_yul_expr(expr_call);
                self.end();
            }
            yul::StmtKind::Expr(expr_call) => self.print_yul_expr(expr_call),
            yul::StmtKind::If(expr, stmts) => {
                let copied = self.print_yul_head_if_disabled(span, stmts);
                if !copied {
                    self.print_word("if "); // 3 chars
                    self.print_yul_expr(expr);
                    self.nbsp(); // 1 char
                }
                self.print_yul_block(stmts, span, copied, 4 + self.estimate_size(expr.span));
            }
            yul::StmtKind::For(yul::StmtFor { init, cond, step, body }) => {
                self.ibox(0);

                // The statements of `init` and `step` are disabled on their own.
                let copied = [
                    span.with_hi(init.span.lo() + BytePos(1)),
                    Span::new(init.span.hi() - BytePos(1), step.span.lo() + BytePos(1)),
                    Span::new(step.span.hi() - BytePos(1), body.span.lo() + BytePos(1)),
                ]
                .into_iter()
                .any(|part| self.inline_config.is_partially_disabled(part))
                    && self.print_yul_head_if_disabled(span, body);
                if !copied {
                    self.print_word("for "); // 4 chars
                    self.print_yul_block(init, init.span, false, 4);
                    self.print_trailing_comment(init.span.hi(), None);

                    // A comment that trails a part of the header ends its line.
                    self.space_if_not_bol();
                    self.print_yul_expr(cond);

                    self.space_if_not_bol();
                    self.print_yul_block(step, step.span, false, self.yul_prefix_len());
                    self.print_trailing_comment(step.span.hi(), None);

                    self.space_if_not_bol();
                }
                self.print_yul_block(body, body.span, copied, self.yul_prefix_len());

                self.end();
            }
            yul::StmtKind::Switch(yul::StmtSwitch { selector, cases }) => {
                if !self.print_span_if_partially_disabled(span.with_hi(selector.span.hi())) {
                    self.print_word("switch ");
                    self.print_yul_expr(selector);
                }
                let mut hi = selector.span.hi();
                self.print_trailing_comment(hi, None);

                for yul::StmtSwitchCase { constant, body, span } in cases.iter() {
                    if !self.is_bol_or_only_ind() {
                        self.cursor.advance_to(hi, true);
                        self.print_sep(Separator::Hardbreak);
                    }
                    self.print_comments(span.lo(), CommentConfig::default().mixed_prev_space());
                    if !self.print_span_if_disabled(*span) {
                        let copied = self.print_yul_head_if_disabled(*span, body);
                        if !copied {
                            if let Some(constant) = constant {
                                self.print_word("case ");
                                self.skip_blank_lines(constant.span.lo());
                                self.print_lit_yul(constant);
                                self.nbsp();
                            } else {
                                self.print_word("default ");
                            }
                        }
                        // The constant does not wrap, so a line that it fills has no space left.
                        let prefix_len = self.yul_prefix_len().min(self.max_space_left(1));
                        self.print_yul_block(body, *span, copied, prefix_len);
                    }
                    hi = span.hi();
                    self.print_trailing_comment(hi, None);
                }
            }
            yul::StmtKind::Leave => self.print_word("leave"),
            yul::StmtKind::Break => self.print_word("break"),
            yul::StmtKind::Continue => self.print_word("continue"),
            yul::StmtKind::FunctionDef(func) => {
                let yul::Function { name, parameters, returns, body } = func;
                let params_hi = parameters
                    .last()
                    .map_or(returns.first().map_or(body.span.lo(), |r| r.span.lo()), |p| {
                        p.span.hi()
                    });

                self.cbox(0);
                if self.print_yul_head_if_disabled(span, body) {
                    self.print_yul_block(body, span, true, 0);
                    self.end();
                    return;
                }
                self.s.ibox(0);
                self.print_word("function ");
                self.print_ident(name);
                self.print_tuple(
                    parameters,
                    span.lo(),
                    params_hi,
                    Self::print_ident,
                    get_span!(),
                    ListFormat::consistent(),
                );
                self.nbsp();
                let has_returns = !returns.is_empty();
                let skip_opening_brace = has_returns;
                if self.can_yul_header_params_be_inlined(func) {
                    self.neverbreak();
                }
                if has_returns {
                    self.commasep(
                        returns,
                        returns.first().map_or(params_hi, |ret| ret.span.lo()),
                        returns.last().map_or(body.span.lo(), |ret| ret.span.hi()),
                        Self::print_ident,
                        get_span!(),
                        ListFormat::yul(Some("->"), Some("{")),
                    );
                }
                self.end();
                self.print_yul_block(body, span, skip_opening_brace, 0);
                self.end();
            }
            yul::StmtKind::VarDecl(idents, expr) => {
                let head = expr.as_ref().map_or(span, |expr| span.until(expr.span));
                let copied = self.print_span_if_partially_disabled(head);
                self.s.ibox(if copied { 0 } else { self.ind });
                if !copied {
                    self.print_word("let ");
                    self.print_yul_vars(idents, Self::print_ident, get_span!());
                    if expr.is_some() {
                        self.print_word(" :=");
                        self.space();
                    }
                }
                if let Some(expr) = expr {
                    self.print_yul_expr(expr);
                }
                self.end();
            }
        }
    }

    /// Prints the variables of a declaration or an assignment. The first one stays on the line, the
    /// other ones get lines of their own if they do not fit or if a comment breaks the line.
    fn print_yul_vars<T>(
        &mut self,
        vars: &'ast [T],
        mut print: impl FnMut(&mut Self, &'ast T),
        mut get_span: impl FnMut(&T) -> Span,
    ) {
        self.s.cbox(0);
        for (pos, var) in vars.iter().delimited() {
            let mut config = CommentConfig::skip_ws().mixed_prev_space();
            if !pos.is_first {
                self.word(",");
                config = config.mixed_no_break();
            }
            self.print_comments(get_span(var).lo(), config);
            if !pos.is_first && !self.is_bol_or_only_ind() {
                self.space();
            }
            print(self, var);
        }
        self.end();
    }

    /// Prints the head of a statement, including the opening brace of its `body`, as-is if a part
    /// of it is disabled.
    fn print_yul_head_if_disabled(&mut self, stmt: Span, body: &yul::Block<'_>) -> bool {
        self.print_span_if_partially_disabled(stmt.with_hi(body.span.lo() + BytePos(1)))
    }

    fn print_yul_expr(&mut self, expr: &'ast yul::Expr<'ast>) {
        let yul::Expr { span, ref kind } = *expr;
        self.skip_blank_lines(span.lo());
        if self.handle_span(span, false) {
            return;
        }

        match kind {
            yul::ExprKind::Path(path) => self.print_path(path, false),
            yul::ExprKind::Call(yul::ExprCall { name, arguments }) => {
                self.print_ident(name);
                let args = span.with_lo(name.span.hi());
                let pos_lo = self.find_uncommented_char(args, '(').unwrap();
                self.print_tuple(
                    arguments,
                    pos_lo,
                    span.hi(),
                    |s, arg| s.print_yul_expr(arg),
                    get_span!(),
                    ListFormat::consistent().break_single(true),
                );
            }
            yul::ExprKind::Lit(lit) => {
                if matches!(&lit.kind, ast::LitKind::Address(_)) {
                    self.print_span_cold(lit.span);
                } else {
                    self.print_lit_yul(lit);
                }
            }
        }
    }

    pub(super) fn print_yul_block(
        &mut self,
        block: &'ast yul::Block<'ast>,
        span: Span,
        skip_opening_brace: bool,
        prefix_len: usize,
    ) {
        self.skip_blank_lines(block.span.lo());
        if self.handle_span(span, false) {
            return;
        }

        // Comments before the brace are printed after it.
        let comment_lo = self.peek_comment_before(block.span.lo()).map(|cmnt| cmnt.pos());
        if !skip_opening_brace {
            let lo = block.span.lo();
            if comment_lo.is_some() {
                // The cursor must not pass comments that are still to be printed.
                self.word("{");
            } else {
                self.print_delimiter_at(lo, "{");
            }
        }

        let inline_lo = comment_lo.unwrap_or(block.span.lo());
        let can_inline_block = if block.len() <= 1
            && !self.is_multiline_yul_block(block)
            && !self.yul_block_breaks(block)
            && !block.first().is_some_and(|stmt| {
                self.has_comment_before_with(stmt.span.lo(), |cmnt| self.breaks_line(cmnt))
            }) {
            let size = self.estimate_size(block.span.with_lo(inline_lo));
            if self.max_space_left(prefix_len) == 0 {
                size + self.config.tab_width < self.space_left()
            } else {
                size + prefix_len < self.space_left()
            }
        } else {
            false
        };
        if can_inline_block {
            self.neverbreak();
            self.print_block_inner(
                block,
                BlockFormat::NoBraces(None),
                |s, stmt| {
                    s.nbsp();
                    s.print_yul_stmt(stmt);
                    if s.peek_comment_before(stmt.span.hi()).is_none()
                        && s.peek_trailing_comment(stmt.span.hi(), None).is_none()
                    {
                        s.nbsp();
                    }
                    s.print_comments(
                        stmt.span.hi(),
                        CommentConfig::skip_ws().mixed_no_break().mixed_post_nbsp(),
                    );
                },
                |b| b.span,
                span.hi(),
            );
            if !block.is_empty() && !self.is_after_space() {
                self.nbsp();
            }
        } else {
            let (mut i, n_args) = (0, block.len().saturating_sub(1));
            self.print_block_inner(
                block,
                BlockFormat::NoBraces(Some(self.ind)),
                |s, stmt| {
                    s.print_yul_stmt(stmt);
                    s.print_comments(stmt.span.hi(), CommentConfig::default());
                    if i == n_args {
                        s.print_trailing_comment(stmt.span.hi(), None);
                    } else {
                        let next_span = block[i + 1].span;
                        s.print_trailing_comment(stmt.span.hi(), Some(next_span.lo()));
                        if !s.is_bol_or_only_ind() && !s.inline_config.is_disabled(stmt.span) {
                            s.cursor.advance_to(stmt.span.hi(), true);
                            s.print_sep(Separator::Hardbreak);
                        }
                        i += 1;
                    }
                },
                |b| b.span,
                span.hi(),
            );
        }
        self.print_yul_brace(span.hi() - BytePos(1), "}");
    }

    /// Returns how much of [`Self::space_left`] the text before a block takes.
    fn yul_prefix_len(&self) -> usize {
        let space_left = self.s.space_left_behind(self.line_space());
        if space_left == 0 {
            // The text already fills the line.
            return self.config.line_length;
        }
        let prefix_len = self.space_left().saturating_sub(space_left);
        // The opening brace is buffered with the text, but does not wrap to a line without space.
        prefix_len + usize::from(prefix_len > 0 && space_left > 1)
    }

    /// Prints the brace at `pos`.
    ///
    /// The source after a disabled brace is copied from the cursor, so the cursor must be exact.
    fn print_yul_brace(&mut self, pos: BytePos, brace: &'static str) {
        if self.inline_config.is_disabled(Span::new(pos, pos + BytePos(1))) {
            self.print_word_at(pos, brace);
        } else {
            self.print_word(brace);
        }
    }

    /// Checks if a block statement `{ ... }` contains more than one line of actual code.
    fn is_multiline_yul_block(&self, block: &'ast yul::Block<'ast>) -> bool {
        if block.stmts.is_empty() {
            return false;
        }
        if !self.same_source_line(block.span.lo(), block.span.hi())
            && let Some(snip) = self.snippet(block.span)
        {
            let code_lines = snip.lines().filter(|line| {
                let trimmed = line.trim();
                // Ignore empty lines and lines with only '{' or '}'
                !trimmed.is_empty()
            });
            return code_lines.count() > 1;
        }
        false
    }

    /// Whether printing `stmt` always emits a line break. A block whose only statement breaks
    /// cannot be kept on one line however short its source was, so `can_inline_block` has to know.
    fn yul_stmt_breaks(&self, stmt: &'ast yul::Stmt<'ast>) -> bool {
        match &stmt.kind {
            // Each case is printed after a hardbreak.
            yul::StmtKind::Switch(..) => true,
            yul::StmtKind::Block(block) => self.yul_block_breaks(block),
            yul::StmtKind::If(_, block) => self.yul_block_breaks(block),
            yul::StmtKind::For(yul::StmtFor { init, step, body, .. }) => {
                self.yul_block_breaks(init)
                    || self.yul_block_breaks(step)
                    || self.yul_block_breaks(body)
            }
            yul::StmtKind::FunctionDef(yul::Function { body, .. }) => self.yul_block_breaks(body),
            _ => false,
        }
    }

    /// Whether printing `block` always emits a line break. Blocks with more than one statement
    /// are never inlined, so they always do.
    fn yul_block_breaks(&self, block: &'ast yul::Block<'ast>) -> bool {
        block.len() > 1 || block.stmts.iter().any(|stmt| self.yul_stmt_breaks(stmt))
    }

    fn estimate_yul_header_params_size(&mut self, func: &yul::Function<'_>) -> usize {
        // '(' + param + (', ' + param) + ')'
        let params = func
            .parameters
            .iter()
            .fold(0, |len, p| if len != 0 { len + 2 } else { 2 } + self.estimate_size(p.span));

        // 'function ' + name + ' ' + params + ' ->'
        9 + self.estimate_size(func.name.span) + 1 + params + 3
    }

    fn can_yul_header_params_be_inlined(&mut self, func: &yul::Function<'_>) -> bool {
        self.estimate_yul_header_params_size(func) <= self.space_left()
    }
}
