use super::{CommentConfig, Separator, State};
use crate::pp::{Printer, SIZE_INFINITY, Token};
use foundry_config::fmt as config;
use itertools::{Either, Itertools};
use solar::parse::{
    Cursor,
    ast::{self, Span},
    interface::BytePos,
};
use std::{borrow::Cow, fmt::Debug};

pub(crate) trait LitExt<'ast> {
    fn is_str_concatenation(&self) -> bool;
}

impl<'ast> LitExt<'ast> for ast::Lit<'ast> {
    /// Checks if a the input literal is a string literal with multiple parts.
    fn is_str_concatenation(&self) -> bool {
        if let ast::LitKind::Str(_, _, parts) = &self.kind { !parts.is_empty() } else { false }
    }
}

/// Language-specific pretty printing. Common for both: Solidity + Yul.
impl<'ast> State<'_, 'ast> {
    pub(super) fn print_lit_inner(&mut self, lit: &'ast ast::Lit<'ast>, is_yul: bool) {
        let ast::Lit { span, symbol, ref kind } = *lit;
        if self.handle_span(span, false) {
            return;
        }

        match *kind {
            ast::LitKind::Str(kind, ..) => {
                self.s.ibox(0);
                let mut literals = lit.literals().peekable();
                while let Some((span, symbol)) = literals.next() {
                    if !self.handle_span(span, false) {
                        let quote_pos = span.lo() + kind.prefix().len() as u32;
                        self.print_str_lit(kind, quote_pos, symbol.as_str());
                    }
                    if let Some((next_span, _)) = literals.peek() {
                        if !self.print_trailing_comment(span.hi(), Some(next_span.lo())) {
                            self.space_if_not_bol();
                        }
                    } else {
                        self.neverbreak();
                    }
                }
                self.end();
            }
            ast::LitKind::Number(_) | ast::LitKind::BigNumber(_) | ast::LitKind::Rational(..) => {
                self.print_num_literal(symbol.as_str(), is_yul);
            }
            ast::LitKind::Address(value) => self.word(value.to_string()),
            ast::LitKind::Bool(value) => self.word(if value { "true" } else { "false" }),
            ast::LitKind::Err(_) => self.word(symbol.to_string()),
        }
    }

    fn print_num_literal(&mut self, source: &str, is_yul: bool) {
        fn strip_underscores_if(b: bool, s: &str) -> Cow<'_, str> {
            if b && s.contains('_') { Cow::Owned(s.replace('_', "")) } else { Cow::Borrowed(s) }
        }

        fn add_underscores(
            out: &mut String,
            config: config::NumberUnderscore,
            string: &str,
            is_dec: bool,
            is_yul: bool,
            reversed: bool,
        ) {
            // The underscore thousand separator is only valid in Solidity decimal numbers.
            // It is not supported by hex numbers, nor Yul literals.
            // https://github.com/foundry-rs/foundry/issues/12111
            if !config.is_thousands() || !is_dec || is_yul || string.len() < 5 {
                out.push_str(string);
                return;
            }

            let chunks = if reversed {
                Either::Left(string.as_bytes().chunks(3))
            } else {
                Either::Right(string.as_bytes().rchunks(3).rev())
            }
            .map(|chunk| std::str::from_utf8(chunk).unwrap());
            for chunk in Itertools::intersperse(chunks, "_") {
                out.push_str(chunk);
            }
        }

        debug_assert!(source.is_ascii(), "{source:?}");

        let config = self.config.number_underscore;
        let is_dec = !["0x", "0b", "0o"].iter().any(|prefix| source.starts_with(prefix));

        let (val, exp) = if is_dec {
            source.split_once(['e', 'E']).unwrap_or((source, ""))
        } else {
            (source, "")
        };
        let (val, fract) = val.split_once('.').unwrap_or((val, ""));

        let strip_underscores = !config.is_preserve() || is_yul;
        let mut val = &strip_underscores_if(strip_underscores, val)[..];
        let mut exp = &strip_underscores_if(strip_underscores, exp)[..];
        let mut fract = &strip_underscores_if(strip_underscores, fract)[..];

        // strip any padded 0's, together with any underscores that would be left dangling
        // (e.g. `1.5_0` -> `1.5`, not `1.5_`), since solc rejects leading/trailing underscores.
        let mut exp_sign = "";
        if is_dec {
            val = val.trim_start_matches(['0', '_']);
            fract = fract.trim_end_matches(['0', '_']);
            (exp_sign, exp) =
                if let Some(exp) = exp.strip_prefix('-') { ("-", exp) } else { ("", exp) };
            // Preserve nonzero exponent prefixes: solc interprets leading-zero exponents as octal.
            if exp.bytes().all(|b| b == b'0' || b == b'_') {
                exp = "";
            }
        }

        let mut out = String::with_capacity(source.len() * 2);
        if val.is_empty() {
            out.push('0');
        } else {
            add_underscores(&mut out, config, val, is_dec, is_yul, false);
        }
        if source.contains('.') {
            out.push('.');
            match (fract.is_empty(), exp.is_empty()) {
                // `X.YeZ`: keep as is
                (false, false) => out.push_str(fract),
                // `X.Y`
                (false, true) => add_underscores(&mut out, config, fract, is_dec, is_yul, true),
                // `X.` -> `X.0`
                (true, _) => out.push('0'),
            };
        }
        if !exp.is_empty() {
            out.push('e');
            out.push_str(exp_sign);
            add_underscores(&mut out, config, exp, is_dec, is_yul, false);
        }

        self.word(out);
    }

    /// `s` should be the *unescaped contents of the string literal*.
    pub(super) fn print_str_lit(&mut self, kind: ast::StrKind, quote_pos: BytePos, s: &str) {
        self.print_comments(quote_pos, CommentConfig::default());
        let s = self.str_lit_to_string(kind, quote_pos, s);
        self.word(s);
    }

    /// `s` should be the *unescaped contents of the string literal*.
    fn str_lit_to_string(&self, kind: ast::StrKind, quote_pos: BytePos, s: &str) -> String {
        let prefix = kind.prefix();
        let quote = match self.config.quote_style {
            config::QuoteStyle::Double => '\"',
            config::QuoteStyle::Single => '\'',
            config::QuoteStyle::Preserve => self.char_at(quote_pos).unwrap_or_default(),
        };
        debug_assert!(matches!(quote, '\"' | '\''), "{quote:?}");
        let s = solar::parse::interface::data_structures::fmt::from_fn(move |f| {
            if matches!(kind, ast::StrKind::Hex) {
                match self.config.hex_underscore {
                    config::HexUnderscore::Preserve => {}
                    config::HexUnderscore::Remove | config::HexUnderscore::Bytes => {
                        let mut clean = s.replace('_', "");
                        if matches!(self.config.hex_underscore, config::HexUnderscore::Bytes) {
                            clean =
                                clean.chars().chunks(2).into_iter().map(|c| c.format("")).join("_");
                        }
                        return f.write_str(&clean);
                    }
                };
            }
            f.write_str(s)
        });
        let mut s = format!("{prefix}{quote}{s}{quote}");

        // If the output is not a single token then revert to the original quote.
        #[allow(unstable_name_collisions)]
        if Cursor::new(&s).exactly_one().is_err() {
            let other_quote = if quote == '\"' { '\'' } else { '\"' };
            {
                let s = unsafe { s.as_bytes_mut() };
                s[prefix.len()] = other_quote as u8;
                s[s.len() - 1] = other_quote as u8;
            }
            debug_assert!(Cursor::new(&s).exactly_one().map(|_| true).unwrap());
        }

        s
    }

    pub(super) fn print_tuple_empty(&mut self, pos_lo: BytePos, pos_hi: BytePos) {
        if self.handle_span(Span::new(pos_lo, pos_hi), true) {
            return;
        }

        self.print_inside_parens(pos_lo, pos_hi, |state| {
            state.s.cbox(state.ind);
            if let Some(cmnt) =
                state.print_comments(pos_hi, CommentConfig::skip_ws().mixed_prev_space())
            {
                if cmnt.is_mixed() {
                    match state.last_token_still_buffered() {
                        // The break after a single mixed comment is always still buffered.
                        Some(Token::Break(_)) => state.s.offset(-state.ind),
                        // An empty doc comment in the line style prints nothing, so the box
                        // opened above is still the last token.
                        Some(Token::Begin(_)) => {}
                        // A run of mixed comments ends without a break, so there is none to
                        // adjust. Print the space that a single comment has before the closing
                        // parenthesis. A run that ends with such an empty doc comment already
                        // has the space of the comment before it, buffered or printed. A disabled
                        // comment is copied verbatim and gets no space.
                        _ if state.cursor.enabled && !state.s.ends_with(' ') => state.nbsp(),
                        _ => {}
                    }
                } else {
                    state.break_offset_if_not_bol(0, -state.ind, false);
                }
            }
            state.end();
        });
    }

    pub(super) fn print_tuple<'a, T, P, S>(
        &mut self,
        values: &'a [T],
        pos_lo: BytePos,
        pos_hi: BytePos,
        mut print: P,
        mut get_span: S,
        format: ListFormat,
    ) where
        P: FnMut(&mut Self, &'a T),
        S: FnMut(&T) -> Span,
    {
        if self.handle_span(Span::new(pos_lo, pos_hi), true) {
            return;
        }

        if values.is_empty() {
            self.print_tuple_empty(pos_lo, pos_hi);
            return;
        }

        if !(values.len() == 1 && format.is_inline()) {
            // Use commasep
            self.print_inside_parens(pos_lo, pos_hi, |state| {
                state.commasep(values, pos_lo, pos_hi, print, get_span, format)
            });
            return;
        }

        // Format single-item inline lists directly without boxes
        self.print_inside_parens(pos_lo, pos_hi, |state| {
            let span = get_span(&values[0]);
            state.s.cbox(state.ind);
            let skip_break = if state.peek_comment_before(span.hi()).is_some() {
                state.hardbreak();
                false
            } else {
                true
            };

            state.print_comments(span.lo(), CommentConfig::skip_ws().mixed_prev_space());
            print(state, &values[0]);

            // Bound the scan to the closing paren. Unbounded, it reaches past the list and claims a
            // comment that trails whatever follows it, such as the modifiers of a function type.
            let last_style = state.print_comments(
                pos_hi,
                CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
            );
            if last_style.is_none_or(|style| style.is_mixed()) && skip_break {
                state.neverbreak();
            } else {
                state.break_offset_if_not_bol(0, -state.ind, false);
            }
            state.end();
        });
    }

    pub(super) fn print_array<'a, T, P, S>(
        &mut self,
        values: &'a [T],
        span: Span,
        print: P,
        get_span: S,
    ) where
        P: FnMut(&mut Self, &'a T),
        S: FnMut(&T) -> Span,
    {
        if self.handle_span(span, false) {
            return;
        }

        self.print_delimiter_at(span.lo(), "[");
        self.commasep(values, span.lo(), span.hi(), print, get_span, ListFormat::compact());
        self.print_closing_delimiter(span.hi(), "]");
    }

    pub(super) fn commasep_opening_logic<T, S>(
        &mut self,
        values: &[T],
        mut get_span: S,
        format: ListFormat,
        manual_opening: bool,
    ) -> bool
    where
        S: FnMut(&T) -> Span,
    {
        let Some(span) = values.first().map(&mut get_span) else {
            return false;
        };

        // If first item is uninformed (just a comma), and it has its own comment, skip it.
        // It will be dealt with when printing the item in the main loop of `commasep`.
        if span.is_dummy()
            && let Some(next_pos) = values.get(1).map(|v| get_span(v).lo())
            && self.peek_comment_before(next_pos).is_some()
        {
            return true;
        }

        // The first item stays on the disabled line of the opening delimiter, or on the line after,
        // which may start with a comment.
        let line_lo = self.peek_comment_before(span.lo()).map_or(span.lo(), |cmnt| cmnt.pos());
        if self.print_disabled_gap(self.cursor.pos, line_lo) && line_lo == span.lo()
            || !self.cursor.enabled && self.print_span_if_disabled(self.cursor.span(span.lo()))
        {
            return true;
        }
        if self.is_behind_copied_line(span.lo()) && self.peek_comment_before(span.lo()).is_none() {
            self.hardbreak();
            if !format.with_delimiters {
                self.s.offset(self.ind);
            }
            return true;
        }

        // A label goes to the next line with its item.
        if format.with_delimiters
            && let Some(label) = self.find_label(span, format)
            && self.peek_comment().is_some_and(|cmnt| cmnt.pos() == label)
        {
            self.space();
            return true;
        }

        // Check for comments before the first item.
        if let Some((cmnt_span, cmnt_style)) =
            self.peek_comment_before(span.lo()).map(|c| (c.span, c.style))
        {
            let cmnt_disabled = self.inline_config.is_disabled(cmnt_span);
            // Handle special formatting for disabled code with isolated comments.
            if self.cursor.enabled && cmnt_disabled && cmnt_style.is_isolated() {
                self.print_sep(Separator::Hardbreak);
                if !format.with_delimiters {
                    self.s.offset(self.ind);
                }
            };

            // If manual opening flag is passed, we simply force the break, and skip the comment.
            // It will be dealt with when printing the item in the main loop of `commasep`.
            if manual_opening {
                self.hardbreak();
                self.s.offset(self.ind);
                return true;
            }

            // A lone own-line comment is printed without breaks, so it also needs the opening
            // break that a run of comments gets.
            if !format.with_delimiters
                && cmnt_style.is_isolated()
                && !cmnt_disabled
                && self
                    .comments
                    .iter()
                    .take_while(|c| c.pos() < span.lo())
                    .filter(|c| !c.style.is_blank())
                    .count()
                    == 1
            {
                self.hardbreak();
                self.s.offset(self.ind);
            }

            let cmnt_config = if format.with_delimiters {
                CommentConfig::skip_ws().mixed_no_break()
            } else {
                CommentConfig::skip_ws().no_breaks().offset(self.ind)
            };
            let last_style =
                self.print_comments(span.lo(), cmnt_config.mixed_prev_space().mixed_ends_line());
            // The first item stays on the disabled line of the comment before it.
            if !self.cursor.enabled && self.print_span_if_disabled(self.cursor.span(span.lo())) {
                return true;
            }
            // Apply spacing based on comment styles.
            if let Some(last_style) = last_style {
                match (cmnt_style.is_mixed(), last_style.is_mixed()) {
                    (true, true) => {
                        if format.breaks_with_comments() {
                            self.hardbreak();
                        } else {
                            self.space();
                        }
                        if !format.with_delimiters && !cmnt_disabled {
                            self.s.offset(self.ind);
                        }
                    }
                    (false, true) => {
                        self.nbsp();
                    }
                    (_, false) if !format.with_delimiters => {
                        if !self.is_bol_or_only_ind() {
                            self.print_sep(Separator::Hardbreak);
                        }
                        if self.is_beginning_of_line() {
                            self.break_offset_if_not_bol(SIZE_INFINITY as usize, self.ind, false);
                        }
                    }
                    _ => {}
                }
            }
            if self.cursor.enabled {
                self.cursor.advance_to(span.lo(), true);
            }
            return true;
        }

        if self.cursor.enabled {
            self.cursor.advance_to(span.lo(), true);
        }

        if !values.is_empty() && !format.with_delimiters {
            format.print_break(true, values.len(), &mut self.s);
            self.s.offset(self.ind);
            return true;
        }

        false
    }

    /// Returns the start of the comments that label an item of a list. They start its source line
    /// and only spaces follow them before the item, so the list breaks before them:
    /// ```solidity
    /// [
    ///     /* USDC */ [HIGH, LOW],
    ///     /* USDT */ [LOW, HIGH]
    /// ]
    /// ```
    pub(super) fn find_label(&self, item: Span, format: ListFormat) -> Option<BytePos> {
        if format.breaks_with_comments() || format.is_inline() || item.is_dummy() {
            return None;
        }
        let mut cmnts = self
            .comments
            .iter()
            .take_while(|cmnt| cmnt.pos() < item.lo())
            .skip_while(|cmnt| !self.same_source_line(cmnt.pos(), item.lo()))
            .peekable();
        let label = cmnts.peek()?.pos();
        (self.starts_source_line(label)
            && self.find_uncommented_char(Span::new(label, item.lo()), ',').is_none()
            && !self.is_disabled_at(label)
            && !self.inline_config.is_disabled(item)
            && cmnts.all(|cmnt| cmnt.lines.len() == 1))
        .then_some(label)
    }

    /// Prints the comments between an item and its comma, so that they stay with their item. A
    /// comment that ends its line has to go behind the comma, like the ones after it. Returns
    /// whether a comment was printed.
    pub(super) fn print_comments_before_comma(
        &mut self,
        item_hi: BytePos,
        list_hi: BytePos,
    ) -> bool {
        if self.peek_comment().is_none_or(|cmnt| !cmnt.style.is_mixed()) {
            return false;
        }
        let Some(comma) = self.find_uncommented_char(Span::new(item_hi, list_hi), ',') else {
            return false;
        };
        let cmnts_hi = self
            .comments
            .iter()
            .take_while(|cmnt| {
                cmnt.pos() < comma
                    && cmnt.style.is_mixed()
                    && !self.inline_config.is_disabled(cmnt.span)
            })
            .last()
            .map(|cmnt| cmnt.span.hi());
        cmnts_hi.is_some_and(|cmnts_hi| {
            self.print_comments(
                cmnts_hi,
                CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
            )
            .is_some()
        })
    }

    pub(super) fn commasep<'a, T, P, S>(
        &mut self,
        values: &'a [T],
        _pos_lo: BytePos,
        pos_hi: BytePos,
        mut print: P,
        mut get_span: S,
        format: ListFormat,
    ) where
        P: FnMut(&mut Self, &'a T),
        S: FnMut(&T) -> Span,
    {
        if values.is_empty() {
            return;
        }

        // We can't simply check `peek_comment_before(pos_hi)` cause we would also account for
        // comments in the child expression, and those don't matter.
        let has_comments =
            // check for comments before the first element
            self.peek_comment_before(get_span(&values[0]).lo()).is_some() ||
            // check for comments between elements
            values.windows(2).any(|w| self.peek_comment_between(get_span(&w[0]).hi(), get_span(&w[1]).lo()).is_some()) ||
            // check for comments after the last element
            self.peek_comment_between(get_span(values.last().unwrap()).hi(), pos_hi).is_some();

        // For calls with opts and args, which should break consistently, we need to skip the
        // wrapping cbox to prioritize call args breaking before the call opts. Because of that, we
        // must manually offset the breaks between args, so that they are properly indented.
        let manual_opening =
            format.is_consistent() && !format.with_delimiters && self.call_with_opts_and_args;
        // When there are comments, we can preserve the cbox, as they will make it break
        let manual_offset = !has_comments && manual_opening;

        let first_lo = get_span(&values[0]).lo();
        let is_single_without_cmnts = values.len() == 1
            && !format.break_single
            && !has_comments
            && !self.is_behind_copied_line(first_lo)
            && self.disabled_gap(self.cursor.pos, first_lo).is_none();
        let skip_first_break = if format.with_delimiters || format.is_inline() {
            self.s.cbox(if format.no_ind { 0 } else { self.ind });
            if is_single_without_cmnts {
                true
            } else {
                self.commasep_opening_logic(values, &mut get_span, format, manual_opening)
            }
        } else {
            let res = self.commasep_opening_logic(values, &mut get_span, format, manual_opening);
            if !manual_offset {
                self.s.cbox(if format.no_ind { 0 } else { self.ind });
            }
            res
        };

        if let Some(sym) = format.prev_symbol() {
            self.word_space(sym);
        } else if is_single_without_cmnts && format.with_space {
            self.nbsp();
        } else if !skip_first_break && !format.is_inline() {
            format.print_break(true, values.len(), &mut self.s);
            if manual_offset {
                self.s.offset(self.ind);
            }
        }

        if format.is_compact() && !(format.breaks_with_comments() && has_comments) {
            self.s.cbox(0);
        }

        let mut last_delimiter_break = !format.with_delimiters;
        let mut skip_last_break =
            is_single_without_cmnts || !format.with_delimiters || format.is_inline();
        let mut force_last_break = false;
        for (i, value) in values.iter().enumerate() {
            let is_last = i == values.len() - 1;
            let cmnt_config = if self.find_label(get_span(value), format).is_some() {
                CommentConfig::skip_ws().mixed_no_break().mixed_post_glued()
            } else {
                CommentConfig::skip_ws().mixed_prev_space()
            };
            if self
                .print_comments(get_span(value).lo(), cmnt_config)
                .is_some_and(|cmnt| cmnt.is_mixed())
                && format.breaks_with_comments()
            {
                self.hardbreak(); // trailing and isolated comments already hardbreak
            }

            // Avoid printing the last uninformed item, so that we can handle line breaks.
            if !(is_last && get_span(value).is_dummy()) {
                print(self, value);
            }

            let next_span = if is_last { None } else { Some(get_span(&values[i + 1])) };
            let next_pos = next_span.map(Span::lo).unwrap_or(pos_hi);
            let value_hi = self.cursor.pos.max(get_span(value).hi());
            let disabled_comma = next_span
                .filter(|next_span| next_span.lo() > value_hi)
                .and_then(|next_span| {
                    self.find_uncommented_char(Span::new(value_hi, next_span.lo()), ',')
                })
                .filter(|&comma| self.is_disabled_at(comma));
            if let Some(comma) = disabled_comma {
                // The comma is copied, with the line break before it if it starts its line.
                self.cursor.advance_to(value_hi, self.cursor.enabled);
                self.print_comments(
                    comma,
                    CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                );
                if !self.print_span_if_disabled(self.cursor.span(comma + BytePos(1))) {
                    self.print_word(",");
                }
            }

            let has_cmnt_before_comma = !is_last
                && disabled_comma.is_none()
                && self.print_comments_before_comma(value_hi, pos_hi);
            let cmnt_before_next =
                self.peek_comment_before(next_pos).map(|cmnt| (cmnt.span, cmnt.style));

            if !is_last && disabled_comma.is_none() {
                // Handle disabled lines with comments after the value, but before the comma.
                if cmnt_before_next.is_some_and(|(cmnt_span, _)| {
                    let span = self.cursor.span(cmnt_span.lo());
                    self.inline_config.is_disabled(span)
                        // NOTE: necessary workaround to patch this edgecase due to lack of spans for the commas.
                        && self.snippet(span).is_some_and(|snip| !snip.contains(','))
                }) {
                    self.print_comments(
                        next_pos,
                        CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                    );
                }
                self.print_word(",");
            }

            if !is_last
                && format.breaks_with_comments()
                && cmnt_before_next.is_some_and(|(cmnt_span, cmnt_style)| {
                    let disabled = self.inline_config.is_disabled(cmnt_span);
                    (cmnt_style.is_mixed() && !disabled)
                        || (cmnt_style.is_isolated()
                            && disabled
                            && !self.continues_disabled_region(cmnt_span.hi()))
                })
            {
                self.hardbreak(); // trailing and isolated comments already hardbreak
            }

            // The next item stays on its disabled line, which may start with a comment.
            if let Some(next_span) = next_span
                && let Some((cmnt_span, _)) = cmnt_before_next
                && !self.is_bol_or_only_ind()
            {
                self.print_disabled_gap(get_span(value).hi(), cmnt_span.lo().min(next_span.lo()));
            }

            // Print trailing comments. A label is printed with its item.
            let comment_config =
                CommentConfig::skip_ws().mixed_no_break().mixed_prev_space().mixed_ends_line();
            let next_line_pos = next_span
                .and_then(|next_span| self.find_label(next_span, format))
                .unwrap_or(next_pos);
            let with_trailing = self.print_comments(next_line_pos, comment_config).is_some();

            if is_last
                && !self.cursor.enabled
                && self.inline_config.is_disabled(self.cursor.span(pos_hi))
            {
                // The closing delimiter stays on the disabled line of the last item.
                let delimiter = self
                    .snippet(self.cursor.span(pos_hi))
                    .map_or(0, |snip| snip.len() - snip.trim_start().len());
                let _ = self.print_span_if_disabled(
                    self.cursor.span(self.cursor.pos + BytePos(delimiter as u32)),
                );
                skip_last_break = true;
                last_delimiter_break = false;
            } else if is_last && with_trailing {
                if self.is_bol_or_only_ind() {
                    // if a trailing comment is printed at the very end, we have to manually adjust
                    // the offset to avoid having a double break.
                    self.break_offset_if_not_bol(0, -self.ind, false);
                } else {
                    self.s.break_offset(SIZE_INFINITY as usize, -self.ind);
                }
                skip_last_break = true;
                last_delimiter_break = false;
            } else if is_last
                && (self.is_behind_copied_line(pos_hi - BytePos(1))
                    || self.disabled_gap(value_hi, pos_hi - BytePos(1)).is_some())
            {
                // The closing delimiter does not join a disabled line, or starts one.
                force_last_break = true;
                skip_last_break = true;
                last_delimiter_break = false;
            }

            // Final break if needed before the next value.
            if let Some(next_span) = next_span
                && !self.is_bol_or_only_ind()
                && !next_span.is_dummy()
            {
                if self.print_disabled_gap(value_hi, next_line_pos)
                    || self.inline_config.is_disabled(next_span)
                {
                    continue;
                }
                if self.is_behind_copied_line(next_line_pos)
                    || has_cmnt_before_comma && format.breaks_with_comments()
                {
                    self.hardbreak();
                } else {
                    format.print_break(false, values.len(), &mut self.s);
                }
                if manual_offset {
                    self.s.offset(self.ind);
                }
            }
        }

        if format.is_compact() && !(format.breaks_with_comments() && has_comments) {
            self.end();
        }
        if force_last_break {
            self.s.break_offset(SIZE_INFINITY as usize, -self.ind);
        }
        if !skip_last_break {
            if let Some(sym) = format.post_symbol() {
                format.print_break(false, values.len(), &mut self.s);
                self.s.offset(-self.ind);
                self.word(sym);
            } else {
                format.print_break(true, values.len(), &mut self.s);
                self.s.offset(-self.ind);
            }
        } else if is_single_without_cmnts && format.with_space {
            self.nbsp();
        } else if let Some(sym) = format.post_symbol() {
            self.nbsp();
            self.word(sym);
        }

        if !manual_offset {
            self.end();
        }
        self.cursor.advance_to(pos_hi, true);

        if last_delimiter_break {
            format.print_break(true, values.len(), &mut self.s);
        }
    }

    pub(super) fn print_path(&mut self, path: &'ast ast::PathSlice, consistent_break: bool) {
        if self.print_span_if_disabled(path.span()) {
            return;
        }

        if consistent_break {
            self.s.cbox(self.ind);
        } else {
            self.s.ibox(self.ind);
        }
        for (i, ident) in path.segments().iter().enumerate() {
            if i > 0 {
                // Comments on either side of the dot go before it.
                self.print_comments(
                    ident.span.lo(),
                    CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                );
                if !self.emit_or_revert {
                    self.zerobreak();
                }
                self.word(".");
            }
            self.print_ident(ident);
        }
        self.end();
    }

    pub(super) fn print_block_inner<T: Debug>(
        &mut self,
        block: &'ast [T],
        block_format: BlockFormat,
        mut print: impl FnMut(&mut Self, &'ast T),
        mut get_block_span: impl FnMut(&'ast T) -> Span,
        pos_hi: BytePos,
    ) {
        // Empty blocks with comments require special attention.
        if block.is_empty() {
            self.print_empty_block(block_format, pos_hi);
            return;
        }

        // update block depth
        self.block_depth += 1;

        // Print multiline block comments.
        let block_lo = get_block_span(&block[0]).lo();
        match block_format {
            BlockFormat::NoBraces(None) => {
                if !self.handle_span(self.cursor.span(block_lo), false) {
                    self.print_comments(
                        block_lo,
                        CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                    );
                }
                self.s.cbox(0);
            }
            BlockFormat::NoBraces(Some(offset)) => {
                let enabled = !self.is_disabled_at(block_lo)
                    && !self.handle_span(self.cursor.span(block_lo), true);
                if enabled || self.cursor.enabled {
                    self.skip_blank_lines(block_lo);
                }
                match self
                    .peek_comment()
                    .and_then(|c| (c.span.hi() <= block_lo).then_some((c.span, c.style)))
                {
                    Some((span, style)) => {
                        if enabled {
                            // Inline config is not disabled and span not handled. The comment may
                            // also end on a later line, which is not disabled.
                            if !self.is_disabled_at(span.lo()) || style.is_isolated() {
                                self.cursor.advance_to(span.lo(), true);
                                self.break_offset(SIZE_INFINITY as usize, offset);
                            }
                            if let Some(cmnt) = self.print_comments(
                                block_lo,
                                CommentConfig::skip_leading_ws(false).offset(offset),
                            ) && !cmnt.is_mixed()
                                && !cmnt.is_blank()
                            {
                                self.s.offset(offset);
                            }
                        } else if style.is_isolated()
                            || (style.is_mixed()
                                && (!self.has_comment_before_with(block_lo, |c| {
                                    self.is_disabled_at(c.pos())
                                }) || (self.cursor.enabled
                                    && !self.same_source_line(span.lo(), self.cursor.pos))))
                        {
                            // Enabled mixed comments share their line with the disabled first
                            // statement, so that line starts after the brace, as it does for an
                            // isolated one. A disabled comment is copied verbatim where it is, so
                            // it only needs that break when it starts a later line.
                            self.print_sep_unhandled(Separator::Hardbreak);
                            self.s.offset(offset);
                        }
                    }
                    None => {
                        if enabled {
                            // A block whose end is copied has no other break that ends this line.
                            // Behind a disabled brace, the rest of its line says nothing about the
                            // space for the first statement.
                            let is_brace_disabled = [self.cursor.pos, pos_hi]
                                .iter()
                                .any(|&hi| self.is_disabled_at(hi - BytePos(1)));
                            if is_brace_disabled {
                                self.hardbreak();
                            } else {
                                self.zerobreak();
                            }
                            self.s.offset(offset);
                        } else if self.cursor.enabled {
                            // A disabled statement on a line of its own stays there.
                            let gap = self.snippet(self.cursor.span(block_lo));
                            self.print_sep_unhandled(
                                if gap.is_some_and(|gap| gap.contains('\n')) {
                                    Separator::Hardbreak
                                } else {
                                    Separator::Space
                                },
                            );
                            self.s.offset(offset);
                            self.cursor.advance_to(block_lo, true);
                        } else {
                            // A statement that is copied in part starts at its first token.
                            self.print_disabled_gap(self.cursor.pos, block_lo);
                        }
                    }
                }
                self.s.cbox(self.ind);
            }
            BlockFormat::Regular => {
                self.print_word("{");
                self.s.cbox(self.ind);
                if !self.handle_span(self.cursor.span(block_lo), false) {
                    // A mixed comment shares its line with the first statement. When the statement
                    // is disabled and copied verbatim, start that line before the comment instead
                    // of breaking between them.
                    let is_first_disabled =
                        self.inline_config.is_disabled(get_block_span(&block[0]));
                    let mixed_before_disabled = is_first_disabled
                        && self
                            .comments
                            .iter()
                            .take_while(|c| c.pos() < block_lo)
                            .filter(|c| !c.style.is_blank())
                            .last()
                            .is_some_and(|c| c.style.is_mixed());
                    // The rest of a disabled line stays beside the brace.
                    let is_line_disabled = self.peek_comment().is_some_and(|cmnt| {
                        !self.starts_source_line(cmnt.pos()) && self.is_disabled_at(cmnt.pos())
                    });
                    // A doc comment printed as `///` starts its own line, so that it is not
                    // glued to the brace. So does one that starts a line in the source, and any
                    // comment that does so before a disabled statement.
                    let is_docs_line = self.config.docs_style == config::DocCommentStyle::Line;
                    if mixed_before_disabled && !is_line_disabled
                        || self.peek_comment_before(block_lo).is_some_and(|c| {
                            c.style.is_mixed()
                                && (c.is_doc && is_docs_line
                                    || (c.is_doc || is_first_disabled)
                                        && self.starts_source_line(c.pos()))
                        })
                    {
                        self.hardbreak_if_nonempty();
                    }
                    if self
                        .print_comments(block_lo, CommentConfig::default())
                        .is_none_or(|cmnt| cmnt.is_mixed() && !mixed_before_disabled)
                    {
                        self.hardbreak_if_nonempty();
                    }
                }
            }
        }

        // Print multiline block statements.
        for (i, stmt) in block.iter().enumerate() {
            let is_last = i == block.len() - 1;
            print(self, stmt);

            let is_disabled = self.inline_config.is_disabled(get_block_span(stmt));
            let (next_enabled, next_lo) = if is_last {
                (false, None)
            } else {
                let next_span = get_block_span(&block[i + 1]);
                (
                    !self.inline_config.is_disabled(next_span),
                    self.peek_comment_before(next_span.lo()).is_none().then_some(next_span.lo()),
                )
            };

            // when this stmt and the next one are enabled, break normally (except if last stmt)
            if !is_disabled
                && next_enabled
                && (!is_last
                    || self.peek_comment_before(pos_hi).is_some_and(|cmnt| cmnt.style.is_mixed()))
            {
                // A part of the next one may still be disabled, starting with this line break.
                if !self.print_gap_on_disabled_line(get_block_span(stmt).hi())
                    && !self.is_bol_or_only_ind()
                {
                    self.cursor.advance_to(get_block_span(stmt).hi(), true);
                    self.print_sep(Separator::Hardbreak);
                }
                continue;
            }
            // A mixed comment is printed without a line break before it, so break here if it starts
            // the line of the next statement, unless that break is copied with the comment.
            if !is_last
                && let Some(cmnt) = self.peek_comment_before(get_block_span(&block[i + 1]).lo())
                && cmnt.style.is_mixed()
                && self.starts_source_line(cmnt.pos())
                && !self.continues_disabled_region(cmnt.span.hi())
            {
                self.hardbreak_if_not_bol();
            }
            // A disabled statement is copied with the line break before it, if that is disabled.
            if !next_enabled
                && let Some(next_lo) = next_lo
                && self.peek_comment().is_none_or(|blank| blank.pos() >= next_lo)
                && !self.is_bol_or_only_ind()
                && !self.print_disabled_gap(get_block_span(stmt).hi(), next_lo)
                && self.copied.is_none_or(|copied| copied.hi() < next_lo)
            {
                self.hardbreak();
            }
            // when this stmt is disabled and the next one is enabled, break if there is no
            // enabled preceding comment. Otherwise the breakpoint is handled by the comment.
            if is_disabled
                && next_enabled
                && let Some(next_lo) = next_lo
                && self
                    .peek_comment_before(next_lo)
                    .is_none_or(|cmnt| self.inline_config.is_disabled(cmnt.span))
                && !self.is_bol_or_only_ind()
            {
                self.print_sep(Separator::Hardbreak);
            }
        }

        self.print_comments(
            pos_hi,
            CommentConfig::skip_trailing_ws().mixed_no_break().mixed_prev_space(),
        );
        // A brace on the disabled line of the last statement stays there.
        let is_brace_copied = !block_format.breaks()
            && !self.cursor.enabled
            && self.cursor.pos < pos_hi
            && self.snippet(self.cursor.span(pos_hi)).is_some_and(|snip| snip.trim_start() == "}")
            && self.same_source_line(self.cursor.pos, pos_hi)
            && self.print_span_if_disabled(self.cursor.span(pos_hi));
        if !block_format.breaks() && !is_brace_copied {
            if !self.last_token_is_break() && !self.is_bol_or_only_ind() {
                self.hardbreak();
                // This is the line break before the brace, unless the source has none.
                if !self.cursor.enabled && self.cursor.pos < pos_hi {
                    self.cursor_next_line();
                }
            }
            self.s.offset(-self.ind);
        }
        self.end();
        if block_format.with_braces() {
            self.print_word_at(pos_hi - BytePos(1), "}");
        }

        // restore block depth
        self.block_depth -= 1;
    }

    fn print_empty_block(&mut self, block_format: BlockFormat, pos_hi: BytePos) {
        let has_braces = block_format.with_braces();

        // Trailing comments are printed after the block, unless others follow them.
        if self.peek_comment_before(pos_hi).is_none()
            || has_braces
                && !self.has_comment_before_with(pos_hi, |cmnt| {
                    !cmnt.style.is_trailing() && !cmnt.style.is_blank()
                })
        {
            if has_braces {
                let braces = if self.config.bracket_spacing { "{ }" } else { "{}" };
                self.word(braces);
            } else {
                self.print_empty_body(pos_hi);
            }
            self.print_comments(pos_hi, CommentConfig::skip_ws());
            return;
        }

        // Any other comments are printed inside the block.
        if has_braces {
            self.word("{");
        }
        let offset =
            if let BlockFormat::NoBraces(Some(off)) = block_format { off } else { self.ind };
        self.print_comments(
            pos_hi,
            CommentConfig::skip_trailing_ws()
                .offset(offset)
                .mixed_no_break()
                .mixed_prev_space()
                .mixed_post_glued(),
        );
        if has_braces {
            self.print_word_at(pos_hi - BytePos(1), "}");
        }
    }

    /// Prints the space between the braces of a body without any code or comments, or copies it if
    /// the closing one, which ends at `hi`, is on a disabled line.
    pub(super) fn print_empty_body(&mut self, hi: BytePos) {
        if !self.print_disabled_gap(self.cursor.pos, hi - BytePos(1)) && self.config.bracket_spacing
        {
            self.nbsp();
        }
    }
}

/// Formatting style for comma-separated lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ListFormat {
    /// The core formatting strategy.
    kind: ListFormatKind,
    /// If `true`, it means that the list already carries indentation.
    no_ind: bool,
    /// If `true`, a single-element list may break.
    break_single: bool,
    /// If `true`, a comment within the list forces a break.
    breaks_cmnts: bool,
    /// If `true`, a space is added after the opening delimiter and before the closing one.
    with_space: bool,
    /// If `true`, the list is enclosed in delimiters.
    with_delimiters: bool,
}

/// The kind of formatting style for a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListFormatKind {
    /// Always breaks for multiple elements.
    AlwaysBreak,
    /// Breaks all elements if any break.
    Consistent,
    /// Attempts to fit all elements in one line, before breaking consistently.
    Compact,
    /// The list is printed inline, without breaks.
    Inline,
    /// Special formatting for Yul return values.
    Yul { sym_prev: Option<&'static str>, sym_post: Option<&'static str> },
}

impl Default for ListFormat {
    fn default() -> Self {
        Self {
            kind: ListFormatKind::Consistent,
            no_ind: false,
            break_single: false,
            breaks_cmnts: false,
            with_space: false,
            with_delimiters: true,
        }
    }
}

impl ListFormat {
    // -- GETTER METHODS -------------------------------------------------------
    pub(crate) const fn prev_symbol(&self) -> Option<&'static str> {
        if let ListFormatKind::Yul { sym_prev, .. } = self.kind { sym_prev } else { None }
    }

    pub(crate) const fn post_symbol(&self) -> Option<&'static str> {
        if let ListFormatKind::Yul { sym_post, .. } = self.kind { sym_post } else { None }
    }

    pub(crate) const fn is_consistent(&self) -> bool {
        matches!(self.kind, ListFormatKind::Consistent)
    }

    pub(crate) const fn is_compact(&self) -> bool {
        matches!(self.kind, ListFormatKind::Compact)
    }

    pub(crate) const fn is_inline(&self) -> bool {
        matches!(self.kind, ListFormatKind::Inline)
    }

    pub(crate) const fn breaks_with_comments(&self) -> bool {
        self.breaks_cmnts
    }

    // -- BUILDER METHODS ------------------------------------------------------
    pub(crate) fn inline() -> Self {
        Self { kind: ListFormatKind::Inline, ..Default::default() }
    }

    pub(crate) fn consistent() -> Self {
        Self { kind: ListFormatKind::Consistent, ..Default::default() }
    }

    pub(crate) fn compact() -> Self {
        Self { kind: ListFormatKind::Compact, ..Default::default() }
    }

    pub(crate) fn prefer_compact(compact: bool) -> Self {
        if compact { Self::compact() } else { Self::consistent() }
    }

    pub(crate) fn always_break() -> Self {
        Self {
            kind: ListFormatKind::AlwaysBreak,
            breaks_cmnts: true,
            break_single: true,
            with_delimiters: true,
            ..Default::default()
        }
    }

    pub(crate) fn yul(sym_prev: Option<&'static str>, sym_post: Option<&'static str>) -> Self {
        Self {
            kind: ListFormatKind::Yul { sym_prev, sym_post },
            breaks_cmnts: true,
            with_delimiters: true,
            ..Default::default()
        }
    }

    pub(crate) const fn without_ind(mut self, without: bool) -> Self {
        if !self.is_inline() {
            self.no_ind = without;
        }
        self
    }

    pub(crate) const fn break_single(mut self, value: bool) -> Self {
        if !self.is_inline() {
            self.break_single = value;
        }
        self
    }

    pub(crate) const fn break_cmnts(mut self) -> Self {
        if !self.is_inline() {
            self.breaks_cmnts = true;
        }
        self
    }

    pub(crate) const fn with_space(mut self, with: bool) -> Self {
        if !self.is_inline() {
            self.with_space = with;
        }
        self
    }

    pub(crate) const fn with_delimiters(mut self, with: bool) -> Self {
        if matches!(self.kind, ListFormatKind::Compact | ListFormatKind::Consistent) {
            self.with_delimiters = with;
        }
        self
    }

    // -- PRINTER METHODS ------------------------------------------------------
    pub(crate) fn print_break(&self, soft: bool, elems: usize, p: &mut Printer) {
        match self.kind {
            ListFormatKind::Inline => p.nbsp(), // CAREFUL: we can't use `pp.offset()` afterwards
            ListFormatKind::AlwaysBreak if elems > 1 || (self.break_single && elems == 1) => {
                p.hardbreak()
            }
            _ => {
                if soft && !self.with_space {
                    p.zerobreak();
                } else {
                    p.space();
                }
            }
        }
    }
}

/// Formatting style for code blocks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockFormat {
    Regular,
    /// Doesn't print braces. Flags the offset that should be applied before opening the block box.
    /// Useful when the caller needs to manually handle the braces.
    NoBraces(Option<isize>),
}

impl BlockFormat {
    pub(crate) const fn with_braces(&self) -> bool {
        !matches!(self, Self::NoBraces(_))
    }
    pub(crate) const fn breaks(&self) -> bool {
        matches!(self, Self::NoBraces(None))
    }
}
