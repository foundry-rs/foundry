use crate::iter::IterDelimited;
use inline_config::InlineConfigItem;
use solar::parse::{
    ast::{CommentKind, Span},
    interface::{BytePos, CharPos, SourceMap, source_map::SourceFile},
    lexer::token::RawTokenKind as TokenKind,
};
use std::fmt;

mod comment;
pub use comment::{Comment, CommentStyle};

pub mod inline_config;

#[derive(Default)]
pub struct Comments {
    comments: std::collections::VecDeque<Comment>,
}

impl fmt::Debug for Comments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Comments")?;
        f.debug_list().entries(self.iter()).finish()
    }
}

impl Comments {
    pub fn new(
        sf: &SourceFile,
        _sm: &SourceMap,
        normalize_cmnts: bool,
        group_cmnts: bool,
        tab_width: Option<usize>,
    ) -> Self {
        let gatherer = CommentGatherer::new(sf, normalize_cmnts, tab_width).gather();

        Self {
            comments: if group_cmnts { gatherer.group().into() } else { gatherer.comments.into() },
        }
    }

    pub fn peek(&self) -> Option<&Comment> {
        self.comments.front()
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Comment> {
        self.comments.pop_front()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Comment> {
        self.comments.iter()
    }

    /// Returns copies of the comments in `span`.
    pub fn in_span(&self, span: Span) -> Self {
        let comments = self.iter().skip_while(|cmnt| cmnt.pos() < span.lo());
        Self { comments: comments.take_while(|cmnt| cmnt.pos() < span.hi()).cloned().collect() }
    }

    /// Adds a new comment at the beginning of the list.
    ///
    /// Should only be used when comments are gathered scattered, and must be manually sorted.
    ///
    /// **WARNING:** This struct works under the assumption that comments are always sorted by
    /// ascending span position. It is the caller's responsibility to ensure that this premise
    /// always holds true.
    pub fn push_front(&mut self, cmnt: Comment) {
        self.comments.push_front(cmnt)
    }

    /// Finds the first trailing comment on the same line as `span_pos`, allowing for `Mixed`
    /// style comments to appear before it.
    ///
    /// Returns the comment and its index in the buffer.
    pub fn peek_trailing(
        &self,
        sm: &SourceMap,
        span_pos: BytePos,
        next_pos: Option<BytePos>,
    ) -> Option<(&Comment, usize)> {
        self.peek_trailing_with(span_pos, next_pos, |pos| {
            sm.lookup_line(pos).ok().map(|line| line.line)
        })
    }

    /// Finds a trailing comment as in [`Self::peek_trailing`], using a known source file.
    ///
    /// All comment positions and `span_pos` must belong to `file`.
    pub fn peek_trailing_in_file(
        &self,
        file: &SourceFile,
        span_pos: BytePos,
        next_pos: Option<BytePos>,
    ) -> Option<(&Comment, usize)> {
        self.peek_trailing_with(span_pos, next_pos, |pos| {
            file.lookup_line(file.relative_position(pos))
        })
    }

    fn peek_trailing_with(
        &self,
        span_pos: BytePos,
        next_pos: Option<BytePos>,
        line_at: impl Fn(BytePos) -> Option<usize>,
    ) -> Option<(&Comment, usize)> {
        self.comments.front()?;
        let mut line = line_at(span_pos);
        for (i, cmnt) in self.iter().enumerate() {
            // If we have moved to the next line, we can stop.
            if line_at(cmnt.pos()) != line {
                break;
            }

            // The comment must start after the given span position.
            if cmnt.pos() < span_pos {
                continue;
            }

            // The comment must be before the next element.
            if cmnt.pos() >= next_pos.unwrap_or_else(|| cmnt.pos() + BytePos(1)) {
                break;
            }

            // Stop when we find a trailing or a non-mixed comment
            match cmnt.style {
                // The next comment can follow on the last line of this one. The lines of a doc
                // comment may be printed as line comments, which nothing can follow.
                CommentStyle::Mixed if !cmnt.is_doc => line = line_at(cmnt.span.hi()),
                CommentStyle::Mixed => {}
                CommentStyle::Trailing => return Some((cmnt, i)),
                // Ends a line that starts with another comment.
                CommentStyle::Isolated if i > 0 => return Some((cmnt, i)),
                _ => break,
            }
        }
        None
    }
}

struct CommentGatherer<'ast> {
    sf: &'ast SourceFile,
    text: &'ast str,
    start_bpos: BytePos,
    pos: usize,
    comments: Vec<Comment>,
    code_to_the_left: bool,
    disabled_block_depth: usize,
    /// A nonzero baseline keeps normalization disabled regardless of formatting directives.
    min_disabled_block_depth: usize,
    tab_width: Option<usize>,
}

impl<'ast> CommentGatherer<'ast> {
    fn new(sf: &'ast SourceFile, normalize_cmnts: bool, tab_width: Option<usize>) -> Self {
        let min_disabled_block_depth = if normalize_cmnts { 0 } else { 1 };
        Self {
            sf,
            text: sf.src.as_str(),
            start_bpos: sf.start_pos,
            pos: 0,
            comments: Vec::new(),
            code_to_the_left: false,
            disabled_block_depth: min_disabled_block_depth,
            min_disabled_block_depth,
            tab_width,
        }
    }

    /// Consumes the gatherer and returns the collected comments.
    fn gather(mut self) -> Self {
        for token in solar::parse::Cursor::new(&self.text[self.pos..]) {
            self.process_token(token);
        }
        self
    }

    /// Post-processes a list of comments to group consecutive comments.
    ///
    /// Necessary for properly indenting multi-line trailing comments, which would
    /// otherwise be parsed as a `Trailing` followed by several `Isolated`.
    fn group(self) -> Vec<Comment> {
        let mut processed = Vec::new();
        let mut cursor = self.comments.into_iter().peekable();
        let line_at = |pos| self.sf.lookup_line(self.sf.relative_position(pos)).unwrap();
        // The comment on a disabled line is copied, so it does not join the ones after it.
        let mut disabled_line = None;

        while let Some(mut current) = cursor.next() {
            let mut ref_line = line_at(current.span.hi());
            if current
                .format_directives()
                .any(|item| matches!(item, Ok(InlineConfigItem::DisableNextLine(()))))
            {
                disabled_line = Some(ref_line + 1);
            }
            if current.kind == CommentKind::Line
                && (current.style.is_trailing() || current.style.is_isolated())
                && current.format_directives().next().is_none()
                && disabled_line != Some(ref_line)
            {
                while let Some(next_comment) = cursor.peek() {
                    if !next_comment.style.is_isolated()
                        || next_comment.kind != CommentKind::Line
                        || next_comment.is_doc != current.is_doc
                        || next_comment.format_directives().next().is_some()
                        || ref_line + 1 != line_at(next_comment.span.lo())
                    {
                        break;
                    }

                    let next_to_merge = cursor.next().unwrap();
                    current.lines.extend(next_to_merge.lines);
                    current.span = current.span.to(next_to_merge.span);
                    ref_line += 1;
                }
            }

            processed.push(current);
        }

        processed
    }

    /// Creates a `Span` relative to the source file's start position.
    fn make_span(&self, range: std::ops::Range<usize>) -> Span {
        Span::new(self.start_bpos + range.start as u32, self.start_bpos + range.end as u32)
    }

    /// Processes a single token from the source.
    fn process_token(&mut self, token: solar::parse::lexer::token::RawToken) {
        let token_range = self.pos..self.pos + token.len as usize;
        let span = self.make_span(token_range.clone());
        let token_text = &self.text[token_range];

        #[allow(clippy::collapsible_match)]
        match token.kind {
            TokenKind::Whitespace => {
                if let Some(mut idx) = token_text.find('\n') {
                    self.code_to_the_left = false;

                    while let Some(next_newline) = token_text[idx + 1..].find('\n') {
                        idx += 1 + next_newline;
                        let pos = self.pos + idx;
                        self.comments.push(Comment {
                            is_doc: false,
                            kind: CommentKind::Line,
                            style: CommentStyle::BlankLine,
                            lines: vec![],
                            span: self.make_span(pos..pos),
                        });
                        // If not disabled, early-exit as we want only a single blank line.
                        if self.disabled_block_depth == 0 {
                            break;
                        }
                    }
                }
            }
            TokenKind::BlockComment { is_doc, .. } => {
                // Whitespace that ends the line is not printed, so it must not affect the style.
                let rest =
                    self.text[self.pos + token.len as usize..].trim_start_matches([' ', '\t']);
                let code_to_the_right = !rest.is_empty() && !rest.starts_with(['\r', '\n']);
                let style = match (self.code_to_the_left, code_to_the_right) {
                    (_, true) => CommentStyle::Mixed,
                    (false, false) => CommentStyle::Isolated,
                    (true, false) => CommentStyle::Trailing,
                };
                let kind = CommentKind::Block;
                let mut comment =
                    Comment { is_doc, kind, style, lines: vec![token_text.into()], span };
                let disabled = self.update_disabled_block_depth(&comment);

                // Measure the opening column, expanding tabs for non-doc comments.
                let pos_in_file = self.start_bpos + BytePos(self.pos as u32);
                let line_begin_in_file = line_begin_pos(self.sf, pos_in_file);
                let line_begin_pos = (line_begin_in_file - self.start_bpos).to_usize();
                let tab_width = if is_doc { 1 } else { self.tab_width.unwrap_or(1) };
                let mut col =
                    CharPos(estimate_line_width(&self.text[line_begin_pos..self.pos], tab_width));

                // To preserve alignment in multi-line non-doc comments, normalize the block based
                // on its least-indented line.
                if !is_doc && token_text.contains('\n') {
                    col = token_text.lines().skip(1).fold(col, |min, line| {
                        if line.is_empty() {
                            return min;
                        }
                        std::cmp::min(
                            CharPos(estimate_line_width(
                                &line[..line.len() - line.trim_start().len()],
                                tab_width,
                            )),
                            min,
                        )
                    })
                };

                if !disabled {
                    comment.lines = self.split_block_comment_into_lines(token_text, is_doc, col);
                }
                self.comments.push(comment)
            }
            TokenKind::LineComment { is_doc } => {
                let mut comment = Comment {
                    is_doc,
                    kind: CommentKind::Line,
                    style: if self.code_to_the_left {
                        CommentStyle::Trailing
                    } else {
                        CommentStyle::Isolated
                    },
                    lines: vec![token_text.into()],
                    span,
                };
                self.update_disabled_block_depth(&comment);
                if self.disabled_block_depth == 0 {
                    comment.lines[0].truncate(token_text.trim_end().len());
                }
                self.comments.push(comment);
            }
            _ => {
                self.code_to_the_left = true;
            }
        }
        self.pos += token.len as usize;
    }

    /// Splits a block comment into lines, ensuring that each line is properly formatted.
    fn split_block_comment_into_lines(
        &self,
        text: &str,
        is_doc: bool,
        col: CharPos,
    ) -> Vec<String> {
        let mut res: Vec<String> = vec![];
        let mut lines = text.lines();
        if let Some(line) = lines.next() {
            let line = line.trim_end();
            // Ensure first line of a doc comment only has the `/**` decorator
            if is_doc && let Some((_, second)) = line.split_once("/**") {
                res.push("/**".to_string());
                if !second.trim().is_empty() {
                    // Ensure last line of a doc comment only has the `*/` decorator
                    if let Some((first, _)) = second.split_once("*/") {
                        // The spaces beside the decorators do not indent the text.
                        let first = first.trim();
                        if !first.is_empty() {
                            res.push(format_doc_block_comment(first, self.tab_width));
                        }
                        res.push(" */".to_string());
                    } else {
                        let line = normalize_block_comment_ws(second, col).trim_end();
                        res.push(format_doc_block_comment(line, self.tab_width));
                    }
                }
            } else {
                res.push(line.to_string());
            }
        }

        for (pos, line) in lines.delimited() {
            let indent_end = line.len() - line.trim_start().len();
            let mut expanded = String::new();
            let line = if !is_doc
                && let Some(tab_width) = self.tab_width
                && line[..indent_end].contains('\t')
            {
                // Trim tab indentation in the same display columns used by the printer.
                expanded.extend(std::iter::repeat_n(
                    ' ',
                    estimate_line_width(&line[..indent_end], tab_width),
                ));
                expanded.push_str(&line[indent_end..]);
                expanded.as_str()
            } else {
                line
            };
            let line = normalize_block_comment_ws(line, col).trim_end().to_string();
            if !is_doc {
                res.push(line);
                continue;
            }
            if pos.is_last {
                // Ensure last line of a doc comment only has the `*/` decorator
                if let Some((first, _)) = line.split_once("*/")
                    && !first.trim().is_empty()
                {
                    res.push(format_doc_block_comment(first.trim_end(), self.tab_width));
                }
                res.push(" */".to_string());
            } else {
                res.push(format_doc_block_comment(&line, self.tab_width));
            }
        }
        res
    }

    /// Tracks disabled blocks and returns whether the comment overlaps a disabled block.
    fn update_disabled_block_depth(&mut self, comment: &Comment) -> bool {
        let mut disabled = self.disabled_block_depth != 0;
        for item in comment.format_directives() {
            match item {
                Ok(InlineConfigItem::DisableStart(())) => {
                    self.disabled_block_depth += 1;
                    disabled = true;
                }
                Ok(InlineConfigItem::DisableEnd(()))
                    if self.disabled_block_depth > self.min_disabled_block_depth =>
                {
                    self.disabled_block_depth -= 1;
                }
                _ => {}
            }
        }
        disabled
    }
}

/// Returns `None` if the first `col` chars of `s` contain a non-whitespace char.
/// Otherwise returns `Some(k)` where `k` is first char offset after that leading
/// whitespace. Note that `k` may be outside bounds of `s`.
fn all_whitespace(s: &str, col: CharPos) -> Option<usize> {
    let mut idx = 0;
    for (i, ch) in s.char_indices().take(col.to_usize()) {
        if !ch.is_whitespace() {
            return None;
        }
        idx = i + ch.len_utf8();
    }
    Some(idx)
}

/// Returns `Some(k)` where `k` is the byte offset of the first non-whitespace char. Returns `k = 0`
/// if `s` starts with a non-whitespace char. If `s` only contains whitespaces, returns `None`.
fn first_non_whitespace(s: &str) -> Option<usize> {
    s.char_indices().find(|(_, ch)| !ch.is_whitespace()).map(|(i, _)| i)
}

/// Returns a slice of `s` with a whitespace prefix removed based on `col`. If the first `col` chars
/// of `s` are all whitespace, returns a slice starting after that prefix.
fn normalize_block_comment_ws(s: &str, col: CharPos) -> &str {
    let len = s.len();
    if let Some(col) = all_whitespace(s, col) {
        return if col < len { &s[col..] } else { "" };
    }
    if let Some(col) = first_non_whitespace(s) {
        return &s[col..];
    }
    s
}

/// Formats a doc block comment line so that they have the ` *` decorator.
fn format_doc_block_comment(line: &str, tab_width: Option<usize>) -> String {
    if line.is_empty() {
        return (" *").to_string();
    }

    // Only a `*` that starts the line is a decorator. A `*` after text belongs to the text.
    if let Some(rest_of_line) = line.trim_start().strip_prefix('*') {
        if rest_of_line.is_empty() {
            (" *").to_string()
        } else if let Some(tab_width) = tab_width {
            let mut normalized = String::from(" *");
            line_with_tabs(
                &mut normalized,
                rest_of_line,
                tab_width,
                Some(Consolidation::MinOneTab),
            );
            normalized
        } else {
            format!(" *{rest_of_line}",)
        }
    } else if let Some(tab_width) = tab_width {
        let mut normalized = String::from(" *\t");
        line_with_tabs(&mut normalized, line, tab_width, Some(Consolidation::WithoutSpaces));
        normalized
    } else {
        format!(" * {line}")
    }
}

pub enum Consolidation {
    MinOneTab,
    WithoutSpaces,
}

/// Normalizes the leading whitespace of a string slice according to a given tab width.
///
/// It aggregates and converts leading whitespace (spaces and tabs) into a representation that
/// maximizes the amount of tabs.
pub fn line_with_tabs(
    output: &mut String,
    line: &str,
    tab_width: usize,
    strategy: Option<Consolidation>,
) {
    // Find the end of the leading whitespace (any sequence of spaces and tabs)
    let first_non_ws = line.find(|c| c != ' ' && c != '\t').unwrap_or(line.len());
    let (leading_ws, rest_of_line) = line.split_at(first_non_ws);

    // Compute its equivalent length and derive the required amount of tabs and spaces
    let total_width =
        leading_ws.chars().fold(0, |width, c| width + if c == ' ' { 1 } else { tab_width });
    let (mut num_tabs, mut num_spaces) = (total_width / tab_width, total_width % tab_width);

    // Adjust based on the desired config
    match strategy {
        Some(Consolidation::MinOneTab) => {
            if num_tabs == 0 && num_spaces != 0 {
                (num_tabs, num_spaces) = (1, 0);
            } else if num_spaces != 0 {
                (num_tabs, num_spaces) = (num_tabs + 1, 0);
            }
        }
        Some(Consolidation::WithoutSpaces) if num_spaces != 0 => {
            (num_tabs, num_spaces) = (num_tabs + 1, 0);
        }
        _ => (),
    };

    // Append the normalized indentation and the rest of the line to the output
    output.extend(std::iter::repeat_n('\t', num_tabs));
    output.extend(std::iter::repeat_n(' ', num_spaces));
    output.push_str(rest_of_line);
}

/// Estimates the display width of a string, accounting for tabs.
pub fn estimate_line_width(line: &str, tab_width: usize) -> usize {
    line.chars().fold(0, |width, c| width + if c == '\t' { tab_width } else { 1 })
}

/// Returns the `BytePos` of the beginning of the current line.
fn line_begin_pos(sf: &SourceFile, pos: BytePos) -> BytePos {
    let pos = sf.relative_position(pos);
    let line_index = sf.lookup_line(pos).unwrap();
    let line_start_pos = sf.lines()[line_index];
    sf.absolute_position(line_start_pos)
}
