use super::{BeginToken, BreakToken, Breaks, IndentStyle, Printer, SIZE_INFINITY, Token};
use std::borrow::Cow;

impl Printer {
    /// "raw box"
    pub fn rbox(&mut self, indent: isize, breaks: Breaks) {
        self.scan_begin(BeginToken { indent: IndentStyle::Block { offset: indent }, breaks });
    }

    /// Inconsistent breaking box
    pub fn ibox(&mut self, indent: isize) {
        self.rbox(indent, Breaks::Inconsistent);
    }

    /// Consistent breaking box
    pub fn cbox(&mut self, indent: isize) {
        self.rbox(indent, Breaks::Consistent);
    }

    pub fn visual_align(&mut self) {
        self.scan_begin(BeginToken { indent: IndentStyle::Visual, breaks: Breaks::Consistent });
    }

    pub fn break_offset(&mut self, n: usize, off: isize) {
        self.scan_break(BreakToken { offset: off, blank_space: n, ..BreakToken::default() });
    }

    pub fn end(&mut self) {
        self.scan_end();
    }

    pub fn eof(mut self) -> String {
        self.scan_eof();
        self.out
    }

    pub fn word(&mut self, w: impl Into<Cow<'static, str>>) {
        self.scan_string(w.into());
    }

    fn spaces(&mut self, n: usize) {
        self.break_offset(n, 0);
    }

    pub fn zerobreak(&mut self) {
        self.spaces(0);
    }

    pub fn space(&mut self) {
        self.spaces(1);
    }

    pub fn hardbreak(&mut self) {
        self.spaces(SIZE_INFINITY as usize);
    }

    pub fn last_token_is_neverbreak(&self) -> bool {
        self.last_token().is_some_and(Token::is_neverbreak)
    }

    pub fn last_token_is_break(&self) -> bool {
        self.last_token().is_some_and(|token| matches!(token, Token::Break(_)))
    }

    pub fn last_token_is_space(&self) -> bool {
        self.last_token().is_some_and(Token::is_space) || self.out.ends_with(' ')
    }

    pub fn is_beginning_of_line(&self) -> bool {
        match self.last_token() {
            // Verbatim-printed source can end with a line break. Regular tokens never contain one.
            Some(Token::String(s)) => s.ends_with('\n'),
            Some(last_token) => last_token.is_hardbreak(),
            None => self.out.is_empty() || self.out.ends_with('\n'),
        }
    }

    /// Attempts to identify whether the current position is:
    ///   1. the beginning of a line (empty)
    ///   2. a line with only indentation (just whitespaces)
    ///
    /// NOTE: this is still an educated guess, based on a heuristic.
    pub fn is_bol_or_only_ind(&self) -> bool {
        for i in self.buf.index_range().rev() {
            let token = &self.buf[i].token;
            if token.is_hardbreak() {
                return true;
            }
            // Verbatim-printed source can contain line breaks; judge by its last line.
            if let Token::String(s) = token
                && let Some(pos) = s.rfind('\n')
            {
                return s[pos + 1..].trim().is_empty();
            }
            if Self::token_has_non_whitespace_content(token) {
                return false;
            }
        }

        let last_line =
            if let Some(pos) = self.out.rfind('\n') { &self.out[pos + 1..] } else { &self.out[..] };

        last_line.trim().is_empty()
    }

    /// Returns whether a hardbreak that is still buffered started the current line. Unlike a line
    /// break inside verbatim-printed source, a hardbreak indents the line.
    pub fn is_bol_after_hardbreak(&self) -> bool {
        for i in self.buf.index_range().rev() {
            match &self.buf[i].token {
                token if token.is_hardbreak() => return true,
                Token::String(s) if s.contains('\n') || !s.trim().is_empty() => return false,
                _ => {}
            }
        }
        false
    }

    /// Returns whether a line break inside verbatim-printed source started the current line, which
    /// then has no indent unless the source indent is printed as well.
    pub fn is_bol_after_verbatim_break(&self) -> bool {
        for i in self.buf.index_range().rev() {
            match &self.buf[i].token {
                Token::String(s) => match s.rfind('\n') {
                    Some(pos) => return s[pos + 1..].trim().is_empty(),
                    None if !s.trim().is_empty() => return false,
                    None => {}
                },
                Token::Break(_) => return false,
                _ => {}
            }
        }
        // A printed line break defers the indent of the next line, unlike a verbatim one.
        self.out.ends_with('\n') && self.pending_indentation == 0
    }

    /// Removes a trailing space from the last word, skipping box boundaries, so that a line
    /// break printed next does not leave trailing whitespace.
    pub fn trim_trailing_space(&mut self) {
        for i in self.buf.index_range().rev() {
            match &self.buf[i].token {
                Token::Begin(_) | Token::End => continue,
                Token::String(s) if s.ends_with(' ') => {
                    self.buf[i].token = Token::String(s.trim_end_matches(' ').to_string().into());
                }
                _ => {}
            }
            return;
        }
        let len = self.out.trim_end_matches(' ').len();
        self.out.truncate(len);
    }

    fn token_has_non_whitespace_content(token: &Token) -> bool {
        match token {
            Token::String(s) => !s.trim().is_empty(),
            _ => false,
        }
    }

    pub(crate) fn hardbreak_tok_offset(offset: isize) -> Token {
        Token::Break(BreakToken {
            offset,
            blank_space: SIZE_INFINITY as usize,
            ..BreakToken::default()
        })
    }

    pub fn hardbreak_if_nonempty(&mut self) {
        self.scan_break(BreakToken {
            blank_space: SIZE_INFINITY as usize,
            if_nonempty: true,
            ..BreakToken::default()
        });
    }

    pub fn neverbreak(&mut self) {
        self.scan_break(BreakToken { never_break: true, ..BreakToken::default() });
    }
}

impl Token {
    pub(crate) const fn is_neverbreak(&self) -> bool {
        if let Self::Break(BreakToken { never_break, .. }) = *self {
            return never_break;
        }
        false
    }

    pub(crate) const fn is_hardbreak(&self) -> bool {
        if let Self::Break(BreakToken { blank_space, never_break, .. }) = *self {
            return blank_space == SIZE_INFINITY as usize && !never_break;
        }
        false
    }

    pub(crate) fn is_space(&self) -> bool {
        match self {
            Self::Break(BreakToken { offset, blank_space, .. }) => {
                *offset == 0 && *blank_space == 1
            }
            Self::String(s) => s.ends_with(' '),
            _ => false,
        }
    }
}
