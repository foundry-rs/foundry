#![allow(clippy::too_many_arguments)]

use super::{
    ChainedNamedCall, CommentConfig, Separator, State,
    common::{BlockFormat, ListFormat},
};
use crate::{
    pp::SIZE_INFINITY,
    state::{CallContext, common::LitExt},
};
use foundry_common::{comments::Comment, iter::IterDelimited};
use foundry_config::fmt::{self as config, MultilineFuncHeaderStyle};
use solar::{
    ast::BoxSlice,
    interface::SpannedOption,
    parse::{
        ast::{self, ImportItems, Span},
        interface::BytePos,
    },
};
use std::{collections::HashMap, fmt::Debug};

#[rustfmt::skip]
macro_rules! get_span {
    () => { |value| value.span };
    (()) => { |value| value.span() };
}

/// Language-specific pretty printing: Solidity.
impl<'ast> State<'_, 'ast> {
    pub(crate) fn print_source_unit(&mut self, source_unit: &'ast ast::SourceUnit<'ast>) {
        // Figure out if the cursor needs to check for CR (`\r`).
        if let Some(item) = source_unit.items.first() {
            self.check_crlf(item.span.to(source_unit.items.last().unwrap().span));
        }
        self.record_expr_int_types(source_unit);

        let mut items = source_unit.items.iter().peekable();
        let mut is_first = true;
        while let Some(item) = items.next() {
            // If imports shouldn't be sorted, or if the item is not an import, print it directly.
            if !self.config.sort_imports || !matches!(item.kind, ast::ItemKind::Import(_)) {
                self.print_item(item, is_first);
                is_first = false;
                if let Some(next_item) = items.peek() {
                    self.separate_items(next_item, false);
                }
                continue;
            }

            // Otherwise, collect a group of consecutive imports and sort them before printing.
            let mut import_group = vec![item];
            while let Some(next_item) = items.peek() {
                // Groups end when the next item is not an import or when there is a blank line.
                if !matches!(next_item.kind, ast::ItemKind::Import(_))
                    || self.has_comment_between(item.span.hi(), next_item.span.lo())
                {
                    break;
                }
                import_group.push(items.next().unwrap());
            }

            import_group.sort_by_key(|item| {
                if let ast::ItemKind::Import(import) = &item.kind {
                    import.path.value.as_str()
                } else {
                    unreachable!("Expected an import item")
                }
            });

            for (pos, group_item) in import_group.iter().delimited() {
                self.print_item(group_item, is_first);
                is_first = false;

                if !pos.is_last {
                    self.hardbreak_if_not_bol();
                }
            }
            if let Some(next_item) = items.peek() {
                self.separate_items(next_item, false);
            }
        }

        self.print_remaining_comments(is_first);
    }

    /// Prints a hardbreak if the item needs an isolated line break.
    fn separate_items(&mut self, next_item: &'ast ast::Item<'ast>, advance: bool) {
        if !item_needs_iso(&next_item.kind) {
            return;
        }
        // A trailing directive can begin a doc group that continues before the next item.
        if self
            .directive_doc_groups
            .iter()
            .any(|group| group.lo() < self.cursor.pos && self.cursor.pos < group.hi())
        {
            return;
        }
        // Never isolate items within a `disable-start`/`disable-end` region, where the source
        // layout is preserved verbatim. The cursor sits right past the line break that follows the
        // previous item, so check the byte that was last copied from the source. Line-based
        // directives such as `disable-line` only opt out of formatting that line's contents, so
        // they keep the isolation break.
        if self.cursor.pos > BytePos(0)
            && self
                .inline_config
                .is_disabled_block(Span::new(self.cursor.pos - BytePos(1), self.cursor.pos))
        {
            return;
        }
        let span = next_item.span;

        let cmnts = self
            .comments
            .iter()
            .filter_map(|c| (c.pos() < span.lo()).then_some(c.style))
            .collect::<Vec<_>>();

        if let Some(first) = cmnts.first()
            && let Some(last) = cmnts.last()
        {
            if !(first.is_blank() || last.is_blank()) {
                self.hardbreak();
                return;
            }
            if advance {
                if self.peek_comment_before(span.lo()).is_some() {
                    self.print_comments(span.lo(), CommentConfig::default());
                } else if self.inline_config.is_disabled(span.shrink_to_lo()) {
                    self.hardbreak();
                    self.cursor.advance_to(span.lo(), true);
                }
            }
        } else {
            self.hardbreak();
        }
    }

    fn print_item(&mut self, item: &'ast ast::Item<'ast>, skip_ws: bool) {
        let ast::Item { span, ref kind, .. } = *item;

        // The comments preceding the item are printed before checking whether it is disabled,
        // because printing a disabled item copies the source verbatim and drops every comment
        // that ends before it.
        let cmnt = self.print_comments(
            span.lo(),
            if skip_ws { CommentConfig::skip_leading_ws(false) } else { CommentConfig::default() },
        );

        if self.print_span_if_disabled(span) {
            if !self.print_trailing_comment(span.hi(), None) && !self.is_bol_or_only_ind() {
                self.print_sep(Separator::Hardbreak);
            }
            return;
        }

        if cmnt.is_some_and(|cmnt| cmnt.is_mixed()) {
            self.zerobreak();
        }

        match kind {
            ast::ItemKind::Pragma(pragma) => self.print_pragma(pragma),
            ast::ItemKind::Import(import) => self.print_import(import),
            ast::ItemKind::Using(using) => self.print_using(using),
            ast::ItemKind::Contract(contract) => self.print_contract(contract, span),
            ast::ItemKind::Function(func) => self.print_function(func),
            ast::ItemKind::Variable(var) => self.print_var_def(var),
            ast::ItemKind::Struct(strukt) => self.print_struct(strukt, span),
            ast::ItemKind::Enum(enm) => self.print_enum(enm, span),
            ast::ItemKind::Udvt(udvt) => self.print_udvt(udvt),
            ast::ItemKind::Error(err) => self.print_error(err),
            ast::ItemKind::Event(event) => self.print_event(event),
        }

        self.cursor.advance_to(span.hi(), true);
        self.print_comments(span.hi(), CommentConfig::default());
        self.print_trailing_comment(span.hi(), None);
        self.hardbreak_if_not_bol();
        self.cursor_next_line();
    }

    fn print_pragma(&mut self, pragma: &'ast ast::PragmaDirective<'ast>) {
        self.word("pragma ");
        match &pragma.tokens {
            ast::PragmaTokens::Version(ident, semver_req) => {
                self.print_ident(ident);
                self.nbsp();
                self.word(semver_req.to_string());
            }
            ast::PragmaTokens::Custom(a, b) => {
                self.print_ident_or_strlit(a);
                if let Some(b) = b {
                    self.nbsp();
                    self.print_ident_or_strlit(b);
                }
            }
            ast::PragmaTokens::Verbatim(tokens) => {
                self.print_tokens(tokens);
            }
        }
        self.word(";");
    }

    fn print_commasep_aliases<'a, I>(&mut self, aliases: I)
    where
        I: Iterator<Item = &'a (ast::Ident, Option<ast::Ident>)>,
        'ast: 'a,
    {
        for (pos, (ident, alias)) in aliases.delimited() {
            self.print_ident(ident);
            if let Some(alias) = alias {
                self.word(" as ");
                self.print_ident(alias);
            }
            if !pos.is_last {
                self.word(",");
                self.space();
            }
        }
    }

    fn print_import(&mut self, import: &'ast ast::ImportDirective<'ast>) {
        let ast::ImportDirective { path, items } = import;
        self.word("import ");

        use config::NamespaceImportStyle as NIStyle;

        match (items, self.config.namespace_import_style) {
            (ImportItems::Plain(None), _) => {
                self.print_ast_str_lit(path);
            }

            (ImportItems::Plain(Some(source_alias)), NIStyle::Preserve | NIStyle::PreferPlain)
            | (ImportItems::Glob(source_alias), NIStyle::PreferPlain) => {
                self.print_ast_str_lit(path);
                self.word(" as ");
                self.print_ident(source_alias);
            }

            (ImportItems::Glob(source_alias), NIStyle::Preserve | NIStyle::PreferGlob)
            | (ImportItems::Plain(Some(source_alias)), NIStyle::PreferGlob) => {
                self.word("*");
                self.word(" as ");
                self.print_ident(source_alias);
                self.word(" from ");
                self.print_ast_str_lit(path);
            }

            (ImportItems::Aliases(aliases), _) => {
                // Check if we should keep single imports on one line
                let use_single_line = self.config.single_line_imports && aliases.len() == 1;

                if use_single_line {
                    self.word("{");
                    if self.config.bracket_spacing {
                        self.nbsp();
                    }
                } else {
                    self.s.cbox(self.ind);
                    self.word("{");
                    self.braces_break();
                }

                if self.config.sort_imports {
                    let mut sorted: Vec<_> = aliases.iter().collect();
                    sorted.sort_by_key(|(ident, _alias)| ident.name.as_str());
                    self.print_commasep_aliases(sorted.into_iter());
                } else {
                    self.print_commasep_aliases(aliases.iter());
                };

                if use_single_line {
                    if self.config.bracket_spacing {
                        self.nbsp();
                    }
                    self.word("}");
                } else {
                    self.braces_break();
                    self.s.offset(-self.ind);
                    self.word("}");
                    self.end();
                }
                self.word(" from ");
                self.print_ast_str_lit(path);
            }
        }
        self.word(";");
    }

    fn print_using(&mut self, using: &'ast ast::UsingDirective<'ast>) {
        let ast::UsingDirective { list, ty, global } = using;
        self.word("using ");
        match list {
            ast::UsingList::Single(path) => self.print_path(path, true),
            ast::UsingList::Multiple(items) => {
                self.s.cbox(self.ind);
                self.word("{");
                self.braces_break();
                for (pos, (path, op)) in items.iter().delimited() {
                    self.print_path(path, true);
                    if let Some(op) = op {
                        self.word(" as ");
                        self.word(op.to_str());
                    }
                    if !pos.is_last {
                        self.word(",");
                        self.space();
                    }
                }
                self.braces_break();
                self.s.offset(-self.ind);
                self.word("}");
                self.end();
            }
        }
        self.word(" for ");
        if let Some(ty) = ty {
            // A mapping that breaks indents its body against the enclosing box, so it gets one
            // here. Other types open their own box.
            let boxed = is_mapping_ty(ty);
            if boxed {
                // Inside the box, a comment before the type moves the break of the box on the
                // next run. Print it first and glue it to the type; the never-break after it
                // keeps the type on the last line of the comment. A comment that prints on more
                // than one line also gets a never-break before it. Without it, the line breaks
                // of the comment count for a library list and split it. A comment on one line
                // stays in that measure, so a list that does not fit with it still breaks.
                if self.peek_comment_before(ty.span.lo()).is_some() {
                    if self.has_comment_before_with(ty.span.lo(), |cmnt| {
                        cmnt.is_doc || cmnt.lines.len() > 1
                    }) {
                        self.neverbreak();
                    }
                    self.print_comments(
                        ty.span.lo(),
                        CommentConfig::skip_ws().mixed_no_break().mixed_post_glued(),
                    );
                    self.neverbreak();
                }
                self.s.ibox(self.ind);
            }
            self.print_ty(ty);
            if boxed {
                self.end();
            }
        } else {
            self.word("*");
        }
        if *global {
            self.word(" global");
        }
        self.word(";");
    }

    fn print_contract(&mut self, c: &'ast ast::ItemContract<'ast>, span: Span) {
        let ast::ItemContract { kind, name, layout, bases, body } = c;
        self.contract = Some(c);
        self.cursor.advance_to(span.lo(), true);

        // Position of the body's opening brace, needed to identify the comments that belong to
        // the contract header. The `is` and `layout` clauses can appear in either order, so the
        // header ends at whichever clause ends last.
        let header_hi = bases
            .last()
            .map(|base| base.span().hi())
            .max(layout.as_ref().map(|layout| layout.span.hi()))
            .unwrap_or(name.span.hi());
        let body_lo = body.first().map_or(span.hi(), |item| item.span.lo());
        let brace = self.find_opening_brace(Span::new(header_hi, body_lo));

        self.s.cbox(self.ind);
        self.ibox(0);
        self.cbox(0);
        self.word_nbsp(kind.to_str());
        self.print_ident(name);
        self.nbsp();

        if let Some(layout) = layout
            && !self.handle_span(layout.span, false)
        {
            self.word("layout at ");
            self.print_expr(layout.slot);
            let breaks = !bases.is_empty() || !self.peek_mixed_comment_before(brace);
            self.print_sep(Separator::SpaceOrNbsp(breaks));
        }

        if let Some(first) = bases.first().map(|base| base.span())
            && let Some(last) = bases.last().map(|base| base.span())
            && self.inline_config.is_disabled(first.to(last))
        {
            _ = self.handle_span(first.until(last), false);
        } else if !bases.is_empty() {
            self.word("is");
            self.space();
            let last = bases.len() - 1;
            for (i, base) in bases.iter().enumerate() {
                if !self.handle_span(base.span(), false) {
                    self.print_modifier_call(base, false);
                    if i != last {
                        self.word(",");
                        if self
                            .print_comments(
                                bases[i + 1].span().lo(),
                                CommentConfig::skip_ws().mixed_prev_space().mixed_post_nbsp(),
                            )
                            .is_none()
                        {
                            self.space();
                        }
                    }
                }
            }
            if self.print_trailing_comment(bases.last().unwrap().span().hi(), None) {
                self.s.offset(-self.ind);
            } else if self.peek_mixed_comment_before(brace) {
                self.nbsp();
            } else {
                self.space();
                self.s.offset(-self.ind);
            }
        }

        // Print the comments preceding the opening brace, otherwise they get relocated into the
        // contract body. They are glued to both the header and the brace, as breaking them apart
        // turns them into trailing comments, which are relocated again on the next run.
        while self.peek_mixed_comment_before(brace) {
            let cmnt = self.next_comment().unwrap();
            if let Some(cmnt) = self.handle_comment(cmnt, true) {
                self.print_comment(cmnt, CommentConfig::skip_ws().mixed_no_break());
            }
            self.nbsp();
        }
        self.end();

        self.print_word("{");
        self.end();
        if body.is_empty() {
            match self.print_comments(span.hi(), CommentConfig::empty_block()) {
                // Adjust the offset of the trailing break from comment printing
                // so the closing brace is not indented
                Some(_) if self.last_token_is_break() => self.s.offset(-self.ind),
                Some(_) => {}
                None if self.config.bracket_spacing => self.nbsp(),
                None => {}
            }
            self.end();
        } else {
            // update block depth
            self.block_depth += 1;

            self.print_sep(Separator::Hardbreak);
            if self.config.contract_new_lines {
                self.hardbreak();
            }
            let body_lo = body[0].span.lo();
            if self.peek_comment_before(body_lo).is_some() {
                self.print_comments(body_lo, CommentConfig::skip_leading_ws(true));
            }

            let mut is_first = true;
            let mut items = body.iter().peekable();
            while let Some(item) = items.next() {
                self.print_item(item, is_first);
                is_first = false;
                if let Some(next_item) = items.peek() {
                    if self.inline_config.is_disabled(next_item.span) {
                        _ = self.handle_span(next_item.span, false);
                    } else {
                        self.separate_items(next_item, true);
                    }
                }
            }

            let cmnt = self.print_comments(span.hi(), CommentConfig::skip_trailing_ws());
            let mut glued = false;
            if self.last_token_is_break() {
                if self.config.contract_new_lines && cmnt.is_some_and(|cmnt| !cmnt.is_blank()) {
                    self.print_sep(Separator::Hardbreak);
                }
                self.s.offset(-self.ind);
            } else {
                glued = self.glue_brace_to_trailing_comments(cmnt.is_some());
            }
            self.end();
            if self.config.contract_new_lines && !glued {
                self.hardbreak_if_nonempty();
            }

            // restore block depth
            self.block_depth -= 1;
        }
        // The cursor is updated with the actual span; a disabled trailing comment of the last item
        // may have already consumed source beyond the closing brace.
        self.word("}");

        self.cursor.advance_to(span.hi(), true);
        self.contract = None;
    }

    /// Glues the closing brace of an item body to a trailing run of mixed comments.
    ///
    /// A trailing run of mixed comments ends in a string token; a break in between would
    /// reclassify the last comment on the next run, so the brace is glued with a hard space.
    /// Bodies that end with a pending break (the caller adjusts its offset instead), an existing
    /// space, or verbatim source that already broke the line are left unchanged.
    ///
    /// Returns `true` if the brace was glued.
    fn glue_brace_to_trailing_comments(&mut self, printed: bool) -> bool {
        if printed
            && !self.last_token_is_break()
            && !self.last_token_is_space()
            && !self.is_beginning_of_line()
        {
            self.nbsp();
            return true;
        }
        false
    }

    fn print_struct(&mut self, strukt: &'ast ast::ItemStruct<'ast>, span: Span) {
        let ast::ItemStruct { name, fields } = strukt;
        let ind = if self.estimate_size(name.span) + 8 >= self.space_left() { self.ind } else { 0 };
        self.s.ibox(self.ind);
        self.word("struct");
        self.space();
        self.print_ident(name);
        self.word(" {");
        if !fields.is_empty() {
            self.break_offset(SIZE_INFINITY as usize, ind);
        }
        self.s.ibox(0);
        for var in fields.iter() {
            self.print_var_def(var);
            if !self.print_trailing_comment(var.span.hi(), None) {
                self.hardbreak();
            }
        }
        let cmnt_config =
            if fields.is_empty() { CommentConfig::empty_block() } else { CommentConfig::skip_ws() };
        let printed = self.print_comments(span.hi(), cmnt_config).is_some();
        if self.last_token_is_break() {
            if ind == 0 {
                self.s.offset(-self.ind);
            }
        } else {
            self.glue_brace_to_trailing_comments(printed);
        }
        self.end();
        self.end();
        self.word("}");
    }

    fn print_enum(&mut self, enm: &'ast ast::ItemEnum<'ast>, span: Span) {
        let ast::ItemEnum { name, variants } = enm;
        self.s.cbox(self.ind);
        self.word("enum ");
        self.print_ident(name);
        self.word(" {");
        self.hardbreak_if_nonempty();
        let mut printed = false;
        for (pos, ast::EnumVariant { name: ident, .. }) in variants.iter().delimited() {
            self.print_comments(ident.span.lo(), CommentConfig::default());
            self.print_ident(ident);
            if !pos.is_last {
                self.word(",");
            }
            printed = self.print_trailing_comment(ident.span.hi(), None);
            if !printed {
                self.hardbreak();
            }
        }
        if self.print_comments(span.hi(), CommentConfig::skip_ws()).is_some() {
            printed = true;
        }
        if self.last_token_is_break() {
            self.s.offset(-self.ind);
        } else {
            self.glue_brace_to_trailing_comments(printed);
        }
        self.end();
        self.word("}");
    }

    fn print_udvt(&mut self, udvt: &'ast ast::ItemUdvt<'ast>) {
        let ast::ItemUdvt { name, ty } = udvt;
        self.word("type ");
        self.print_ident(name);
        self.word(" is ");
        self.print_ty(ty);
        self.word(";");
    }

    // NOTE(rusowsky): Functions are the only source unit item that handle inline (disabled) format
    fn print_function(&mut self, func: &'ast ast::ItemFunction<'ast>) {
        let ast::ItemFunction { kind, ref header, ref body, body_span } = *func;
        let ast::FunctionHeader {
            name,
            ref parameters,
            visibility,
            state_mutability: sm,
            virtual_,
            ref override_,
            ref returns,
            ..
        } = *header;

        self.s.cbox(self.ind);

        // Print fn name and params
        _ = self.handle_span(self.cursor.span(header.span.lo()), false);
        self.print_word(kind.to_str());
        if let Some(name) = name {
            self.print_sep(Separator::Nbsp);
            self.print_ident(&name);
            self.cursor.advance_to(name.span.hi(), true);
        }
        self.s.cbox(-self.ind);
        let header_style = self.config.multiline_func_header;
        let params_format = match header_style {
            MultilineFuncHeaderStyle::ParamsAlways => ListFormat::always_break(),
            MultilineFuncHeaderStyle::All
                if header.parameters.len() > 1 && !self.can_header_be_inlined(func) =>
            {
                ListFormat::always_break()
            }
            MultilineFuncHeaderStyle::AllParams
                if !header.parameters.is_empty() && !self.can_header_be_inlined(func) =>
            {
                ListFormat::always_break()
            }
            _ => ListFormat::consistent().break_cmnts().break_single(
                // ensure fn params are always breakable when there is a single `Contract.Struct`
                parameters.len() == 1
                    && matches!(
                        &parameters[0].ty,
                        ast::Type { kind: ast::TypeKind::Custom(ty), .. } if ty.segments().len() > 1
                    ),
            ),
        };
        self.print_parameter_list(parameters, parameters.span, params_format);
        self.end();

        // Like the head of a statement, the rest of the header is copied if a part is disabled.
        let header_hi = if body.is_some() { body_span.lo() + BytePos(1) } else { body_span.hi() };
        // The parameters of a modifier without parentheses have no span.
        let params_hi = name.map_or(BytePos(0), |name| name.span.hi()).max(parameters.span.hi());
        let rest = Span::new(params_hi, header_hi);
        let spaces = self.snippet(rest).map_or(0, |s| s.len() - s.trim_start().len());
        if self
            .inline_config
            .is_partially_disabled(rest.with_lo(rest.lo() + BytePos(spaces as u32)))
        {
            self.end();
            if let Some(body) = body {
                self.copy_head_and_print_block(rest, body, body_span.hi());
            } else {
                self.copy_span(rest);
            }
            self.print_comment_after_function(body_span);
            return;
        }

        // Map attributes to their corresponding comments
        let (mut map, attributes, first_attrib_pos) =
            AttributeCommentMapper::new(returns.as_ref(), body_span.lo()).build(self, header);

        let mut handle_pre_cmnts = |this: &mut Self, span: Span| -> bool {
            if this.inline_config.is_disabled(span)
                // Note: `map` is still captured from the outer scope, which is fine.
                && let Some((pre_cmnts, ..)) = map.remove(&span.lo())
            {
                for (pos, cmnt) in pre_cmnts.into_iter().delimited() {
                    if pos.is_first && cmnt.style.is_isolated() && !this.is_bol_or_only_ind() {
                        this.print_sep(Separator::Hardbreak);
                    }
                    if let Some(cmnt) = this.handle_comment(cmnt, false) {
                        this.print_comment(cmnt, CommentConfig::skip_ws().mixed_post_nbsp());
                    }
                    if pos.is_last {
                        return true;
                    }
                }
            }
            false
        };

        let skip_attribs = returns.as_ref().is_some_and(|ret| {
            let attrib_span = Span::new(first_attrib_pos, ret.span.lo());
            handle_pre_cmnts(self, attrib_span);
            self.handle_span(attrib_span, false)
        });
        let skip_returns = {
            let pos = if skip_attribs { self.cursor.pos } else { first_attrib_pos };
            let ret_span = Span::new(pos, body_span.lo());
            handle_pre_cmnts(self, ret_span);
            self.handle_span(ret_span, false)
        };

        let attrib_box = self.config.multiline_func_header.params_first()
            || (self.config.multiline_func_header.attrib_first()
                && !self.can_header_params_be_inlined(func));
        if attrib_box {
            self.s.cbox(0);
        }
        if !(skip_attribs || skip_returns) {
            // Print fn attributes in correct order
            if let Some(v) = visibility {
                self.print_fn_attribute(v.span, &mut map, &mut |s| s.word(v.to_str()));
            }
            if let Some(sm) = sm
                && !matches!(*sm, ast::StateMutability::NonPayable)
            {
                self.print_fn_attribute(sm.span, &mut map, &mut |s| s.word(sm.to_str()));
            }
            if let Some(v) = virtual_ {
                self.print_fn_attribute(v, &mut map, &mut |s| s.word("virtual"));
            }
            if let Some(o) = override_ {
                self.print_fn_attribute(o.span, &mut map, &mut |s| s.print_override(o));
            }
            for m in attributes.iter().filter(|a| matches!(a.kind, AttributeKind::Modifier(_))) {
                if let AttributeKind::Modifier(modifier) = m.kind {
                    let is_base = self.is_modifier_a_base_contract(kind, modifier);
                    self.print_fn_attribute(m.span, &mut map, &mut |s| {
                        s.print_modifier_call(modifier, is_base)
                    });
                }
            }
        }
        if !skip_returns
            && let Some(ret) = returns
            && !ret.is_empty()
        {
            if !self.handle_span(self.cursor.span(ret.span.lo()), false) {
                if !self.is_bol_or_only_ind() && !self.last_token_is_space() {
                    self.print_sep(Separator::Space);
                }
                self.cursor.advance_to(ret.span.lo(), true);
                self.print_word("returns ");
            }
            self.print_parameter_list(
                ret,
                ret.span,
                ListFormat::consistent(), // .with_cmnts_break(false),
            );
            self.rewind_cursor_to_disabled(ret.span.hi());
        }

        // Print fn body
        if let Some(body) = body {
            self.copied_starts.clear();
            if self.inline_config.is_partially_disabled(body_span) {
                self.collect_copied_starts(body);
            }

            if self.handle_span(self.cursor.span(body_span.lo()), false) {
                // Print spacing if necessary. Updates cursor.
            } else {
                if let Some(cmnt) = self.peek_comment_before(body_span.lo()) {
                    if cmnt.style.is_mixed() {
                        // These shouldn't update the cursor, as we've already dealt with it above
                        self.space();
                        self.s.offset(-self.ind);
                        self.print_comments(body_span.lo(), CommentConfig::skip_ws());
                    } else {
                        // A trailing line comment moves to its own line, where it is isolated on
                        // the next run, so break explicitly and let it be
                        // printed as isolated.
                        if cmnt.style.is_trailing()
                            && matches!(cmnt.kind, ast::CommentKind::Line)
                            && !cmnt.is_doc
                        {
                            self.hardbreak();
                        } else {
                            self.zerobreak();
                        }
                        self.s.offset(-self.ind);
                        self.print_comments(body_span.lo(), CommentConfig::skip_ws());
                        self.s.offset(-self.ind);
                    }
                } else {
                    // If there are no modifiers, overrides, nor returns never break
                    if header.modifiers.is_empty()
                        && header.override_.is_none()
                        && returns.as_ref().is_none_or(|r| r.is_empty())
                        && (header.visibility().is_none() || body.is_empty())
                    {
                        self.nbsp();
                    } else {
                        self.space();
                        self.s.offset(-self.ind);
                    }
                }
                self.cursor.advance_to(body_span.lo(), true);
            }
            self.print_word("{");
            self.end();
            if attrib_box {
                self.end();
            }

            self.print_block_without_braces(body, body_span.hi(), Some(self.ind));
            self.print_closing_brace(body_span.hi());
        } else {
            self.print_comments(body_span.lo(), CommentConfig::skip_ws().mixed_prev_space());
            self.end();
            if attrib_box {
                self.end();
            }
            self.neverbreak();
            self.print_word(";");
        }
        self.print_comment_after_function(body_span);
    }

    fn print_comment_after_function(&mut self, body_span: Span) {
        if let Some(cmnt) = self.peek_trailing_comment(body_span.hi(), None) {
            if cmnt.is_doc {
                // trailing doc comments after the fn body are isolated
                // these shouldn't update the cursor, as this is our own formatting
                self.hardbreak();
                self.hardbreak();
            }
            self.print_trailing_comment(body_span.hi(), None);
        }
    }

    fn print_fn_attribute(
        &mut self,
        span: Span,
        map: &mut AttributeCommentMap,
        print_fn: &mut dyn FnMut(&mut Self),
    ) {
        match map.remove(&span.lo()) {
            Some((pre_cmnts, inner_cmnts, post_cmnts)) => {
                // Print preceding comments. The separator before the attribute is printed below,
                // so a mixed comment must not add one of its own or the two become a blank line.
                let mut previous_mixed = false;
                for cmnt in pre_cmnts {
                    // A line comment after a mixed comment becomes isolated once the header wraps.
                    if previous_mixed
                        && cmnt.style.is_trailing()
                        && matches!(cmnt.kind, ast::CommentKind::Line)
                    {
                        self.hardbreak_if_not_bol();
                    }
                    previous_mixed = cmnt.style.is_mixed();
                    let Some(cmnt) = self.handle_comment(cmnt, false) else {
                        continue;
                    };
                    self.print_comment(
                        cmnt,
                        CommentConfig::default().mixed_no_break_post().mixed_prev_space(),
                    );
                }
                // Push the inner comments back to the queue, so that they are printed in their
                // intended place.
                for cmnt in inner_cmnts.into_iter().rev() {
                    self.comments.push_front(cmnt);
                }
                let enabled = if self.handle_span(span, false) {
                    false
                } else {
                    if !self.is_bol_or_only_ind() {
                        self.space();
                    }
                    self.ibox(0);
                    print_fn(self);
                    self.cursor.advance_to(span.hi(), true);
                    true
                };
                // Print subsequent comments.
                for cmnt in post_cmnts {
                    let Some(cmnt) = self.handle_comment(cmnt, false) else {
                        continue;
                    };
                    self.print_comment(cmnt, CommentConfig::default().mixed_prev_space());
                }
                if enabled {
                    self.end();
                }
            }
            // Fallback for attributes not in the map (should never happen)
            None => {
                if !self.is_bol_or_only_ind() {
                    self.space();
                }
                print_fn(self);
                self.cursor.advance_to(span.hi(), true);
            }
        }
    }

    fn is_modifier_a_base_contract(
        &self,
        kind: ast::FunctionKind,
        modifier: &'ast ast::Modifier<'ast>,
    ) -> bool {
        // Add `()` in functions when the modifier is a base contract.
        // HACK: heuristics:
        // 1. exactly matches the name of a base contract as declared in the `contract is`;
        // this does not account for inheritance;
        let is_contract_base = self.contract.is_some_and(|contract| {
            contract
                .bases
                .iter()
                .any(|contract_base| contract_base.name.to_string() == modifier.name.to_string())
        });
        // 2. assume that title case names in constructors are bases.
        // LEGACY: constructors used to also be `function NameOfContract...`; not checked.
        let is_constructor = matches!(kind, ast::FunctionKind::Constructor);
        // LEGACY: we are checking the beginning of the path, not the last segment.
        is_contract_base
            || (is_constructor
                && modifier.name.first().name.as_str().starts_with(char::is_uppercase))
    }

    fn print_error(&mut self, err: &'ast ast::ItemError<'ast>) {
        let ast::ItemError { name, parameters } = err;
        self.word("error ");
        self.print_ident(name);
        self.print_parameter_list(
            parameters,
            parameters.span,
            if self.config.prefer_compact.errors() {
                ListFormat::compact()
            } else {
                ListFormat::consistent()
            },
        );
        self.word(";");
    }

    fn print_event(&mut self, event: &'ast ast::ItemEvent<'ast>) {
        let ast::ItemEvent { name, parameters, anonymous } = event;
        self.word("event ");
        self.print_ident(name);
        self.print_parameter_list(
            parameters,
            parameters.span,
            if self.config.prefer_compact.events() {
                ListFormat::compact().break_cmnts()
            } else {
                ListFormat::consistent().break_cmnts()
            },
        );
        if *anonymous {
            self.word(" anonymous");
        }
        self.word(";");
    }

    fn print_var_def(&mut self, var: &'ast ast::VariableDefinition<'ast>) {
        self.print_var(var, true);
        self.word(";");
    }

    /// Prints the RHS of an assignment or variable initializer.
    fn print_assign_rhs(
        &mut self,
        rhs: &'ast ast::Expr<'ast>,
        lhs_size: usize,
        space_left: usize,
        ty: Option<&ast::TypeKind<'ast>>,
        cache: bool,
    ) {
        // Only measure assignments that can break, before printing consumes leading comments.
        let rhs_layout = (!self.inline_assignments).then(|| {
            // Check if the total expression overflows but the RHS would fit alone on a new line.
            // This helps keep the RHS together on a single line when possible.
            let rhs_size = if is_binary_expr(&rhs.kind)
                && !self.has_comment_between(rhs.span.lo(), rhs.span.hi())
            {
                self.estimate_binary_size(rhs)
            } else if assignment_member_depth(rhs) >= 2
                && self.peek_comment_before(rhs.span.lo()).is_none()
            {
                // These chains can break before a member after collapsing their terminal
                // delimiters. Size that collapsed form before choosing the
                // assignment break instead.
                self.estimate_assignment_size(rhs.span)
            } else {
                self.estimate_size(rhs.span)
            };
            let overflows = lhs_size + rhs_size >= space_left;
            let fits_alone = rhs_size + self.config.tab_width < space_left;
            let fits_alone_no_cmnts =
                fits_alone && !self.has_comment_between(rhs.span.lo(), rhs.span.hi());
            let force_break = overflows && fits_alone_no_cmnts;
            (rhs_size, fits_alone, fits_alone_no_cmnts, force_break)
        });

        if lhs_size <= space_left {
            self.neverbreak();
        }

        // Handle comments before the RHS expression
        if let Some(cmnt) = self.peek_comment_before(rhs.span.lo())
            && self.inline_config.is_disabled(cmnt.span)
        {
            self.print_sep(Separator::Nbsp);
        }
        if self
            .print_comments(
                rhs.span.lo(),
                CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
            )
            .is_some_and(|cmnt| cmnt.is_trailing())
        {
            self.break_offset_if_not_bol(SIZE_INFINITY as usize, self.ind, false);
        }

        // A certified inline body must not acquire source-dependent assignment hard breaks.
        let Some((rhs_size, fits_alone, fits_alone_no_cmnts, force_break)) = rhs_layout else {
            self.nbsp();
            self.neverbreak();
            self.print_expr(rhs);
            self.var_init = cache;
            return;
        };

        // Match on expression kind to determine formatting strategy
        match &rhs.kind {
            ast::ExprKind::Lit(lit, ..) if lit.is_str_concatenation() => {
                // String concatenations stay on the same line with nbsp
                self.print_sep(Separator::Nbsp);
                self.neverbreak();
                self.s.ibox(self.ind);
                self.print_expr(rhs);
                self.end();
            }
            ast::ExprKind::Lit(..) if ty.is_none() && !fits_alone => {
                // Long string in assign expr goes on its own line
                self.print_sep(Separator::Space);
                self.s.offset(self.ind);
                self.print_expr(rhs);
            }
            ast::ExprKind::Binary(lhs, op, _) => {
                let print_inline = |this: &mut Self| {
                    this.print_sep(Separator::Nbsp);
                    this.neverbreak();
                    this.print_expr(rhs);
                };
                let print_with_break = |this: &mut Self, force_break: bool| {
                    if !this.is_bol_or_only_ind() {
                        if force_break {
                            this.print_sep(Separator::Hardbreak);
                        } else {
                            this.print_sep(Separator::Space);
                        }
                    }
                    this.s.offset(this.ind);
                    this.s.ibox(this.ind);
                    this.print_expr(rhs);
                    this.end();
                };

                // Binary expressions: check if we need to break and indent
                if force_break {
                    print_with_break(self, true);
                } else if self.estimate_lhs_size(rhs, op) + lhs_size > space_left {
                    if has_complex_successor(&rhs.kind, true)
                        && get_callee_head_size(lhs) + lhs_size <= space_left
                    {
                        // Keep complex exprs (where callee fits) inline, as they will have breaks
                        if is_call(&lhs.kind) {
                            self.s.ibox(-self.ind);
                            print_inline(self);
                            self.end();
                        } else {
                            print_inline(self);
                        }
                    } else {
                        print_with_break(self, false);
                    }
                }
                // Otherwise, if expr fits, ensure no breaks
                else {
                    print_inline(self);
                }
            }
            _ => {
                // General case: handle calls, complex successors, and other expressions
                let callee_doesnt_fit = if let ast::ExprKind::Call(call_expr, ..) = &rhs.kind {
                    let callee_size = get_callee_head_size(call_expr);
                    callee_size + lhs_size > space_left
                        && callee_size + self.config.tab_width < space_left
                } else {
                    false
                };

                if (lhs_size + 1 >= space_left && !is_call_chain(&rhs.kind, false))
                    || callee_doesnt_fit
                {
                    self.s.ibox(self.ind);
                } else {
                    self.s.ibox(0);
                };

                if has_complex_successor(&rhs.kind, true)
                    && !matches!(&rhs.kind, ast::ExprKind::Member(..))
                {
                    // delegate breakpoints to `self.commasep(..)` for complex successors
                    if !self.is_bol_or_only_ind() {
                        let needs_offset = !callee_doesnt_fit
                            && rhs_size + lhs_size + 1 >= space_left
                            && fits_alone_no_cmnts;
                        let separator = if callee_doesnt_fit || needs_offset {
                            Separator::Space
                        } else {
                            Separator::Nbsp
                        };
                        self.print_sep(separator);
                        if needs_offset {
                            self.s.offset(self.ind);
                        }
                    }
                } else {
                    if !self.is_bol_or_only_ind() {
                        self.print_sep_unhandled(Separator::Space);
                    }
                    // apply type-dependent indentation if type info is available
                    if let Some(ty) = ty
                        && matches!(ty, ast::TypeKind::Elementary(..) | ast::TypeKind::Mapping(..))
                    {
                        self.s.offset(self.ind);
                    }
                }
                self.print_expr(rhs);
                self.end();
            }
        }

        self.var_init = cache;
    }

    fn print_var(&mut self, var: &'ast ast::VariableDefinition<'ast>, is_var_def: bool) {
        let ast::VariableDefinition {
            span,
            ty,
            visibility,
            mutability,
            data_location,
            override_,
            indexed,
            name,
            initializer,
        } = var;

        if self.handle_span(*span, false) {
            return;
        }

        let eq_pos = initializer.as_ref().map(|init| {
            let lo = name.map_or(ty.span.hi(), |name| name.span.hi());
            self.find_uncommented_char(Span::new(lo, init.span.lo()), '=').unwrap()
        });

        // Like the head of a statement, the source up to the initializer is copied if a part of it
        // is disabled.
        if is_var_def
            && let Some(name) = name
            && let head = span.with_hi(eq_pos.map_or(name.span.hi(), |pos| pos + BytePos(1)))
            && self.inline_config.is_partially_disabled(head)
        {
            self.copy_span(head);
            if let Some(init) = initializer {
                if self.is_on_copied_line(init.span.lo())
                    && self.print_span_if_disabled(self.cursor.span(init.span.lo()))
                {
                    self.print_expr(init);
                } else {
                    let space_left = self.space_left();
                    self.print_assign_rhs(init, 0, space_left, Some(&ty.kind), self.var_init);
                }
            }
            return;
        }

        // NOTE(rusowsky): this is hacky but necessary to properly estimate if we figure out if we
        // have double breaks (which should have double indentation) or not.
        // Alternatively, we could achieve the same behavior with a new box group that supports
        // "continuation" which would only increase indentation if its parent box broke.
        let init_space_left = self.space_left();
        let mut pre_init_size = self.estimate_type_size(ty);

        // Non-elementary types use commasep which has its own padding.
        self.s.ibox(0);
        if override_.is_some() {
            self.s.cbox(self.ind);
        } else {
            self.s.ibox(self.ind);
        }
        self.print_ty(ty);

        self.print_attribute(visibility.map(|v| v.to_str()), is_var_def, &mut pre_init_size);
        self.print_attribute(mutability.map(|m| m.to_str()), is_var_def, &mut pre_init_size);
        self.print_attribute(data_location.map(|d| d.to_str()), is_var_def, &mut pre_init_size);

        if let Some(override_) = override_ {
            if self
                .print_comments(override_.span.lo(), CommentConfig::skip_ws().mixed_prev_space())
                .is_none()
            {
                self.print_sep(Separator::SpaceOrNbsp(is_var_def));
            }
            self.ibox(0);
            self.print_override(override_);
            pre_init_size += self.estimate_size(override_.span) + 1;
        }

        if *indexed {
            self.print_attribute(indexed.then_some("indexed"), is_var_def, &mut pre_init_size);
        }

        if let Some(ident) = name {
            self.print_sep(Separator::SpaceOrNbsp(is_var_def && override_.is_none()));
            self.print_comments(
                ident.span.lo(),
                CommentConfig::skip_ws().mixed_no_break().mixed_post_nbsp(),
            );
            self.print_ident(ident);
            pre_init_size += self.estimate_size(ident.span) + 1;
        }
        if let Some(init) = initializer {
            let cache = self.var_init;
            self.var_init = true;

            pre_init_size += 2;
            self.print_word_at(eq_pos.unwrap(), " =");
            if override_.is_some() {
                self.end();
            }
            self.end();

            self.print_assign_rhs(init, pre_init_size, init_space_left, Some(&ty.kind), cache);
        } else {
            if override_.is_some() {
                self.end();
            }
            self.end();
        }
        self.end();
    }

    fn print_attribute(
        &mut self,
        attribute: Option<&'static str>,
        is_var_def: bool,
        size: &mut usize,
    ) {
        if let Some(s) = attribute {
            self.print_sep(Separator::SpaceOrNbsp(is_var_def));
            self.print_word(s);
            *size += s.len() + 1;
        }
    }

    fn print_parameter_list(
        &mut self,
        parameters: &'ast [ast::VariableDefinition<'ast>],
        span: Span,
        format: ListFormat,
    ) {
        if self.handle_span(span, false) {
            return;
        }

        self.print_tuple(
            parameters,
            span.lo(),
            span.hi(),
            |fmt, var| fmt.print_var(var, false),
            get_span!(),
            format,
        );
    }

    fn print_ident_or_strlit(&mut self, value: &'ast ast::IdentOrStrLit) {
        match value {
            ast::IdentOrStrLit::Ident(ident) => self.print_ident(ident),
            ast::IdentOrStrLit::StrLit(strlit) => self.print_ast_str_lit(strlit),
        }
    }

    /// Prints a raw AST string literal, which is unescaped.
    fn print_ast_str_lit(&mut self, strlit: &'ast ast::StrLit) {
        self.print_str_lit(ast::StrKind::Str, strlit.span.lo(), strlit.value.as_str());
    }

    fn print_ty(&mut self, ty: &'ast ast::Type<'ast>) {
        if self.handle_span(ty.span, false) {
            return;
        }

        match &ty.kind {
            &ast::TypeKind::Elementary(ty) => 'b: {
                match ty {
                    // `address payable` is normalized to `address`.
                    ast::ElementaryType::Address(true) => {
                        self.word("address payable");
                        break 'b;
                    }
                    // Integers are normalized to long form.
                    ast::ElementaryType::Int(size) | ast::ElementaryType::UInt(size) => {
                        match (self.config.int_types, size.bits_raw()) {
                            (config::IntTypes::Short, 0 | 256)
                            | (config::IntTypes::Preserve, 0) => {
                                let short = match ty {
                                    ast::ElementaryType::Int(_) => "int",
                                    ast::ElementaryType::UInt(_) => "uint",
                                    _ => unreachable!(),
                                };
                                self.word(short);
                                break 'b;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                self.word(ty.to_abi_str());
            }
            ast::TypeKind::Array(ast::TypeArray { element, size }) => {
                self.print_ty(element);
                let open_bracket = self
                    .find_uncommented_char(Span::new(element.span.hi(), ty.span.hi()), '[')
                    .unwrap();
                self.print_comments(
                    open_bracket,
                    CommentConfig::skip_ws().mixed_prev_space().mixed_post_nbsp(),
                );
                if let Some(size) = size {
                    self.word("[");
                    self.print_expr(size);
                    self.word("]");
                } else {
                    self.word("[]");
                }
            }
            ast::TypeKind::Function(ast::TypeFunction {
                parameters,
                visibility,
                state_mutability,
                returns,
            }) => {
                self.cbox(0);
                self.word("function");
                self.print_parameter_list(parameters, parameters.span, ListFormat::inline());

                if let Some(v) = visibility {
                    self.space();
                    self.word(v.to_str());
                }
                if let Some(sm) = state_mutability
                    && !matches!(**sm, ast::StateMutability::NonPayable)
                {
                    self.space();
                    self.word(sm.to_str());
                }
                if let Some(ret) = returns
                    && !ret.is_empty()
                {
                    self.nbsp();
                    self.word("returns");
                    self.nbsp();
                    self.print_parameter_list(
                        ret,
                        ret.span,
                        ListFormat::consistent(), // .with_cmnts_break(false),
                    );
                }
                self.end();
            }
            ast::TypeKind::Mapping(ast::TypeMapping { key, key_name, value, value_name }) => {
                self.word("mapping(");
                self.s.cbox(0);
                if let Some(cmnt) = self.peek_comment_before(key.span.lo()) {
                    if cmnt.style.is_mixed() {
                        self.print_comments(
                            key.span.lo(),
                            CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                        );
                        self.break_offset_if_not_bol(SIZE_INFINITY as usize, 0, false);
                    } else {
                        self.print_comments(key.span.lo(), CommentConfig::skip_ws());
                    }
                }
                // Fitting a mapping in one line takes, at least, 16 chars (one-char var name):
                // 'mapping(' + {key} + ' => ' {value} ') ' + {name} + ';'
                // To be more conservative, we use 18 to decide whether to force a break or not.
                else if 18
                    + self.estimate_type_size(key)
                    + key_name.map(|k| self.estimate_size(k.span)).unwrap_or(0)
                    + self.estimate_type_size(value)
                    + value_name.map(|v| self.estimate_size(v.span)).unwrap_or(0)
                    >= self.space_left()
                {
                    self.hardbreak();
                } else {
                    self.zerobreak();
                }
                self.s.cbox(0);
                self.print_ty(key);
                if let Some(ident) = key_name {
                    if self
                        .print_comments(
                            ident.span.lo(),
                            CommentConfig::skip_ws()
                                .mixed_no_break()
                                .mixed_prev_space()
                                .mixed_post_nbsp(),
                        )
                        .is_none()
                    {
                        self.nbsp();
                    }
                    self.print_ident(ident);
                }
                // NOTE(rusowsky): unless we add more spans to solar, using `value.span.lo()`
                // consumes "comment6" of which should be printed after the `=>`
                self.print_comments(
                    value.span.lo(),
                    CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                );
                if !self.is_bol_or_only_ind() {
                    self.space();
                }
                self.s.offset(self.ind);
                self.word("=> ");
                self.s.ibox(self.ind);
                self.print_ty(value);
                if let Some(ident) = value_name {
                    self.neverbreak();
                    if self
                        .print_comments(
                            ident.span.lo(),
                            CommentConfig::skip_ws()
                                .mixed_no_break()
                                .mixed_prev_space()
                                .mixed_post_nbsp(),
                        )
                        .is_none()
                    {
                        self.nbsp();
                    }
                    self.print_ident(ident);
                    if self
                        .peek_comment_before(ty.span.hi())
                        .is_some_and(|cmnt| cmnt.style.is_mixed())
                    {
                        self.neverbreak();
                        self.print_comments(
                            value.span.lo(),
                            CommentConfig::skip_ws().mixed_no_break(),
                        );
                    }
                }
                self.end();
                self.end();
                if self
                    .print_comments(
                        ty.span.hi(),
                        CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                    )
                    .is_some_and(|cmnt| !cmnt.is_mixed())
                {
                    self.break_offset_if_not_bol(0, -self.ind, false);
                } else {
                    self.zerobreak();
                    self.s.offset(-self.ind);
                }
                self.end();
                self.word(")");
            }
            ast::TypeKind::Custom(path) => self.print_path(path, false),
        }
    }

    fn print_override(&mut self, override_: &'ast ast::Override<'ast>) {
        let ast::Override { span, paths } = override_;
        if self.handle_span(*span, false) {
            return;
        }
        self.word("override");
        if !paths.is_empty() {
            if self.config.override_spacing {
                self.nbsp();
            }
            self.print_tuple(
                paths,
                span.lo(),
                span.hi(),
                |this, path| this.print_path(path, false),
                get_span!(()),
                ListFormat::consistent(), // .with_cmnts_break(false),
            );
        }
    }

    /* --- Expressions --- */
    /// Prints an expression by matching on its variant and delegating to the appropriate
    /// printer method, handling all Solidity expression kinds.
    fn print_expr(&mut self, expr: &'ast ast::Expr<'ast>) {
        let ast::Expr { span, ref kind } = *expr;
        // Drop blank lines before an expression (not after a comment): they cannot be kept when the
        // enclosing statement is inlined, which is decided ignoring them.
        self.print_comments(span.lo(), CommentConfig::skip_leading_ws(false));
        self.skip_cr_before_disabled(span);
        if self.handle_span(span, true) {
            return;
        }

        match kind {
            ast::ExprKind::Array(exprs) => {
                self.print_array(exprs, expr.span, |this, e| this.print_expr(e), get_span!())
            }
            ast::ExprKind::Assign(lhs, None, rhs) => self.print_assign_expr(lhs, rhs),
            ast::ExprKind::Assign(lhs, Some(op), rhs) => self.print_bin_expr(lhs, op, rhs, true),
            ast::ExprKind::Binary(lhs, op, rhs) => self.print_bin_expr(lhs, op, rhs, false),
            ast::ExprKind::Call(call_expr, call_args) => {
                let cache = self.call_with_opts_and_args;
                let chained_named_call_cache = self.chained_named_call;
                // Keep calls within a chained callee inline when they fit, so a multiline named
                // argument list does not force an earlier break inside the callee.
                let keep_inline = chained_named_call_cache
                    .is_some_and(|call| call.keep_inline && call.callee.contains(expr.span))
                    && !self.has_comments_between_elements(call_args.span, call_args.exprs());
                self.call_with_opts_and_args = is_call_with_opts_and_args(&expr.kind);
                let named_args_size = if call_args.is_empty() {
                    4 + usize::from(self.config.bracket_spacing)
                } else {
                    2
                };
                self.chained_named_call = (matches!(call_args.kind, ast::CallArgsKind::Named(_))
                    && is_call_chain(&call_expr.kind, true))
                .then(|| ChainedNamedCall {
                    callee: call_expr.span,
                    keep_inline: !call_chain_contains_options(call_expr)
                        && !self.has_comment_between(call_expr.span.lo(), call_expr.span.hi())
                        && self
                            .estimate_call_chain_size(call_expr)
                            .is_some_and(|size| size + named_args_size <= self.space_left()),
                })
                .or_else(|| {
                    chained_named_call_cache.filter(|call| call.callee.contains(expr.span))
                });
                let list_format = if keep_inline {
                    ListFormat::inline()
                } else {
                    ListFormat::compact().break_cmnts().break_single(true)
                };
                let terminal_callee = call_expr.peel_parens();
                let callee_has_breakable_comment = self
                    .has_breakable_comment_between(call_expr.span.lo(), terminal_callee.span.lo())
                    || self.has_breakable_comment_between(
                        terminal_callee.span.hi(),
                        call_expr.span.hi(),
                    )
                    || if let ast::ExprKind::Member(member_expr, ident) = &terminal_callee.kind {
                        self.has_breakable_comment_between(member_expr.span.hi(), ident.span.lo())
                    } else {
                        false
                    };
                self.print_member_or_call_chain(
                    call_expr,
                    MemberOrCallArgs::CallArgs(
                        self.estimate_call_args_size(call_args.span),
                        self.has_comments_between_elements(call_args.span, call_args.exprs()),
                    ),
                    |s| {
                        let callee_suffix_can_break = callee_has_breakable_comment
                            || match &terminal_callee.kind {
                                ast::ExprKind::Member(member_expr, _) => {
                                    s.member_suffix_emits_break(terminal_callee, member_expr)
                                }
                                ast::ExprKind::Index(..) => !s.skip_index_break,
                                _ => false,
                            };
                        s.print_call_args(
                            call_args,
                            list_format.without_ind(s.return_bin_expr).with_delimiters(
                                !s.call_with_opts_and_args
                                    || s.call_stack
                                        .last()
                                        .is_some_and(|call| call.is_chained() && call.has_indent),
                            ),
                            get_callee_head_size(call_expr),
                            callee_suffix_can_break,
                        );
                    },
                );
                self.call_with_opts_and_args = cache;
                self.chained_named_call = chained_named_call_cache;
            }
            ast::ExprKind::CallOptions(expr, named_args) => {
                // the flag is only meant to be used to format the call args
                let cache = self.call_with_opts_and_args;
                self.call_with_opts_and_args = false;

                self.print_expr(expr);
                self.print_named_args(named_args, span.hi(), false);

                // restore cached value
                self.call_with_opts_and_args = cache;
            }
            ast::ExprKind::Delete(expr) => {
                self.print_word_at(span.lo(), "delete ");
                self.print_expr(expr);
            }
            ast::ExprKind::Ident(ident) => self.print_ident(ident),
            ast::ExprKind::Index(expr, kind) => self.print_index_expr(span, expr, kind),
            ast::ExprKind::Lit(lit, unit) => {
                self.print_lit_inner(lit, false);
                if let Some(unit) = unit {
                    self.nbsp();
                    self.word(unit.to_str());
                }
            }
            ast::ExprKind::Member(member_expr, ident) => {
                self.print_member_or_call_chain(
                    member_expr,
                    MemberOrCallArgs::Member(self.estimate_size(ident.span)),
                    |s| {
                        let has_mixed_comment = s
                            .peek_comment_between(member_expr.span.hi(), ident.span.lo())
                            .is_some_and(|comment| comment.style.is_mixed());
                        let break_before_suffix = if has_mixed_comment {
                            s.print_comments(
                                ident.span.lo(),
                                CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                            );
                            true
                        } else {
                            !s.print_trailing_comment(member_expr.span.hi(), Some(ident.span.lo()))
                                && s.peek_comment_between(member_expr.span.hi(), ident.span.lo())
                                    .is_none()
                                && s.member_suffix_emits_break(expr, member_expr)
                        };
                        if break_before_suffix {
                            s.zerobreak();
                        }
                        s.word(".");
                        s.print_ident(ident);
                    },
                );
            }
            ast::ExprKind::New(ty) => {
                self.print_word_at(span.lo(), "new ");
                self.print_ty(ty);
            }
            ast::ExprKind::Payable(args) => {
                self.word("payable");
                self.print_call_args(args, ListFormat::compact().break_cmnts(), 7, false);
            }
            ast::ExprKind::Ternary(cond, then, els) => self.print_ternary_expr(cond, then, els),
            ast::ExprKind::Tuple(exprs) => self.print_tuple(
                exprs,
                span.lo(),
                span.hi(),
                |this, expr| match expr.as_ref() {
                    SpannedOption::Some(expr) => this.print_expr(expr),
                    SpannedOption::None(span) => {
                        this.print_comments(
                            span.hi(),
                            CommentConfig::skip_ws().mixed_no_break_post(),
                        );
                    }
                },
                |expr| match expr.as_ref() {
                    SpannedOption::Some(expr) => expr.span,
                    // Manually handled by printing the comment when `None`
                    SpannedOption::None(..) => Span::DUMMY,
                },
                ListFormat::compact().break_single(is_binary_expr(&expr.kind)),
            ),
            ast::ExprKind::TypeCall(ty) => {
                self.word("type");
                self.print_tuple(
                    std::slice::from_ref(ty),
                    span.lo(),
                    span.hi(),
                    Self::print_ty,
                    get_span!(),
                    ListFormat::consistent(),
                );
            }
            ast::ExprKind::Type(ty) => self.print_ty(ty),
            ast::ExprKind::Unary(un_op, expr) => {
                let prefix = un_op.kind.is_prefix();
                let op = un_op.kind.to_str();
                if prefix {
                    self.word(op);
                }
                self.print_expr(expr);
                if !prefix {
                    debug_assert!(un_op.kind.is_postfix());
                    self.word(op);
                }
            }
            ast::ExprKind::Err(_) => self.print_span(span),
        }
        self.cursor.advance_to(span.hi(), true);
    }

    /// Prints a simple assignment expression of the form `lhs = rhs`.
    fn print_assign_expr(&mut self, lhs: &'ast ast::Expr<'ast>, rhs: &'ast ast::Expr<'ast>) {
        let cache = self.var_init;
        self.var_init = true;

        let space_left = self.space_left();
        let lhs_size = self.estimate_size(lhs.span);
        // Normalize only indexes that the existing layout keeps together. Longer indexes keep
        // their own breaks, so their source delimiter padding remains relevant to that layout.
        let lhs_size = if matches!(lhs.kind, ast::ExprKind::Index(..))
            && lhs_size + 2 <= space_left
            && !self.has_comment_between(lhs.span.lo(), rhs.span.lo())
        {
            self.estimate_assignment_size(lhs.span)
        } else {
            lhs_size
        };
        self.print_expr(lhs);
        let eq_pos = self.find_uncommented_char(lhs.span.between(rhs.span), '=');
        self.print_word_at(eq_pos.unwrap(), " =");
        self.print_assign_rhs(rhs, lhs_size + 2, space_left, None, cache);
    }

    /// Prints a binary operator expression. Handles operator chains and formatting.
    fn print_bin_expr(
        &mut self,
        lhs: &'ast ast::Expr<'ast>,
        bin_op: &ast::BinOp,
        rhs: &'ast ast::Expr<'ast>,
        is_assign: bool,
    ) {
        let prev_chain = self.binary_expr;
        let is_chain = prev_chain.is_some_and(|prev| prev == bin_op.kind.group());

        // Opening box if starting a new operator chain.
        if !is_chain {
            self.binary_expr = Some(bin_op.kind.group());

            let indent = if (is_assign && has_complex_successor(&rhs.kind, true))
                || self.call_stack.is_nested()
                    && is_call_chain(&lhs.kind, false)
                    && self.estimate_size(lhs.span) >= self.space_left()
            {
                0
            } else {
                self.ind
            };
            self.s.ibox(indent);
        }

        // Print LHS.
        self.print_expr(lhs);

        // Handle assignment (`+=`, etc.) vs binary ops (`+`, `*`, etc.).
        let no_trailing_comment = !self.print_trailing_comment(lhs.span.hi(), Some(rhs.span.lo()));
        let lhs_end = lhs.span.with_lo(lhs.span.hi() - BytePos(1));
        if is_assign {
            if no_trailing_comment && !self.print_op_trailing_comment(bin_op.span, rhs.span.lo()) {
                self.nbsp();
            }
            let op = bin_op.kind.to_str();
            self.print_word_at(bin_op.span.lo(), op);
            self.print_word_at(bin_op.span.lo() + BytePos(op.len() as u32), "= ");
        } else if no_trailing_comment
            && self.copied.is_some_and(|copied| copied.contains(lhs_end))
            && self.inline_config.is_disabled(lhs_end.with_hi(rhs.span.lo()))
        {
            // The operator continues the disabled line that was copied up to here.
            self.print_span_cold(self.cursor.span(rhs.span.lo()));
        } else {
            if no_trailing_comment
                && self
                    .print_comments(
                        bin_op.span.lo(),
                        CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                    )
                    .is_none_or(|cmnt| cmnt.is_mixed())
                && !self.print_op_trailing_comment(bin_op.span, rhs.span.lo())
            {
                if self.inline_config.is_disabled(lhs_end)
                    && !self.inline_config.is_disabled(bin_op.span)
                    && !self.same_source_line(lhs.span.hi(), bin_op.span.lo())
                {
                    // Nothing moves onto the disabled line.
                    self.hardbreak_if_not_bol();
                } else if !self.config.pow_no_space || !matches!(bin_op.kind, ast::BinOpKind::Pow) {
                    self.space_if_not_bol();
                } else if !self.is_bol_or_only_ind() && !self.last_token_is_break() {
                    self.zerobreak();
                }
            }

            self.print_word_at(bin_op.span.lo(), bin_op.kind.to_str());

            if !self.config.pow_no_space || !matches!(bin_op.kind, ast::BinOpKind::Pow) {
                self.print_word_at(bin_op.span.hi(), " ");
            }
        }

        // Print RHS with optional ibox if mixed comment precedes.
        let rhs_has_mixed_comment =
            self.peek_comment_before(rhs.span.lo()).is_some_and(|cmnt| cmnt.style.is_mixed());
        if rhs_has_mixed_comment {
            self.ibox(0);
            // Glue the comments to the RHS: a break after them would leave them at the end of the
            // operator's line, which turns them into trailing comments on the next run. The
            // never-break stops `wrap_comments` from splitting them.
            self.print_comments(
                rhs.span.lo(),
                CommentConfig::skip_ws().mixed_no_break().mixed_post_glued(),
            );
            self.neverbreak();
            self.print_expr(rhs);
            self.end();
        } else {
            self.print_expr(rhs);
        }

        // End current box if this was top-level in the chain.
        if !is_chain {
            self.binary_expr = prev_chain;
            self.end();
        }
    }

    /// Prints a trailing comment that directly follows an operator before the operator, as it is
    /// printed when the operator ends the line. Otherwise the comment ends up after the operator
    /// on the operand's line, and the next run moves it. A disabled comment stays in place, as it
    /// is copied verbatim with the code it disables.
    fn print_op_trailing_comment(&mut self, op: Span, rhs_lo: BytePos) -> bool {
        self.peek_comment_between(op.hi(), rhs_lo).is_some_and(|cmnt| {
            cmnt.style.is_trailing() && !self.inline_config.is_disabled(cmnt.span)
        }) && self.print_trailing_comment(op.hi(), Some(rhs_lo))
    }

    /// Prints an indexing expression.
    fn print_index_expr(
        &mut self,
        span: Span,
        expr: &'ast ast::Expr<'ast>,
        kind: &'ast ast::IndexKind<'ast>,
    ) {
        self.print_expr(expr);
        let open_pos = self.find_uncommented_char(expr.span.between(span.shrink_to_hi()), '[');
        self.print_word_at(open_pos.unwrap(), "[");
        self.s.cbox(self.ind);

        let mut skip_break = false;
        let mut zerobreak = |this: &mut Self| {
            if this.skip_index_break {
                skip_break = true;
            } else {
                this.zerobreak();
            }
        };
        match kind {
            ast::IndexKind::Index(Some(inner_expr)) => {
                zerobreak(self);
                self.print_expr(inner_expr);
            }
            ast::IndexKind::Index(None) => {}
            ast::IndexKind::Range(start, end) => {
                if let Some(start_expr) = start {
                    if self
                        .print_comments(start_expr.span.lo(), CommentConfig::skip_ws())
                        .is_none_or(|s| s.is_mixed())
                    {
                        zerobreak(self);
                    }
                    self.print_expr(start_expr);
                } else {
                    zerobreak(self);
                }

                self.word(":");

                if let Some(end_expr) = end {
                    self.s.ibox(self.ind);
                    if start.is_some() {
                        zerobreak(self);
                    }
                    self.print_comments(
                        end_expr.span.lo(),
                        CommentConfig::skip_ws()
                            .mixed_prev_space()
                            .mixed_no_break()
                            .mixed_post_nbsp(),
                    );
                    self.print_expr(end_expr);
                }

                // Trailing comment handling.
                let is_trailing = if let Some(style) = self.print_comments(
                    span.hi(),
                    CommentConfig::skip_ws().mixed_no_break().mixed_prev_space(),
                ) {
                    skip_break = true;
                    style.is_trailing()
                } else {
                    false
                };

                // Adjust indentation and line breaks.
                match (skip_break, end.is_some()) {
                    (true, true) => {
                        self.break_offset_if_not_bol(0, -2 * self.ind, false);
                        self.end();
                        if !is_trailing {
                            self.break_offset_if_not_bol(0, -self.ind, false);
                        }
                    }
                    (true, false) => {
                        self.break_offset_if_not_bol(0, -self.ind, false);
                    }
                    (false, true) => {
                        self.end();
                    }
                    _ => {}
                }
            }
        }

        if !skip_break {
            self.zerobreak();
            self.s.offset(-self.ind);
        }

        self.end();
        self.word("]");
    }

    /// Prints a ternary expression of the form `cond ? then : else`.
    fn print_ternary_expr(
        &mut self,
        cond: &'ast ast::Expr<'ast>,
        then: &'ast ast::Expr<'ast>,
        els: &'ast ast::Expr<'ast>,
    ) {
        self.s.cbox(self.ind);
        self.s.ibox(0);

        let print_sub_expr = |this: &mut Self, span_lo, prefix, expr: &'ast ast::Expr<'ast>| {
            match prefix {
                Some((prefix, prefix_pos)) => {
                    // A trailing comment places its own space before it, and the space below
                    // follows the comments, so neither may be doubled here.
                    if this.peek_comment_before(span_lo).is_some_and(|c| !c.style.is_trailing()) {
                        this.space();
                    }
                    this.print_comments(span_lo, CommentConfig::skip_ws().mixed_no_break_post());
                    this.end();
                    if !this.is_bol_or_only_ind() {
                        this.space();
                    }
                    this.s.ibox(0);
                    this.print_word_at(prefix_pos, prefix);
                }
                None => {
                    this.print_comments(expr.span.lo(), CommentConfig::skip_ws());
                }
            };
            this.print_expr(expr);
        };

        // conditional expression
        self.s.ibox(-self.ind);
        print_sub_expr(self, then.span.lo(), None, cond);
        self.end();
        // then expression
        let question_pos = self.find_uncommented_char(cond.span.between(then.span), '?');
        print_sub_expr(self, then.span.lo(), Some(("? ", question_pos.unwrap())), then);
        // else expression
        let colon_pos = self.find_uncommented_char(then.span.between(els.span), ':');
        print_sub_expr(self, els.span.lo(), Some((": ", colon_pos.unwrap())), els);

        self.end();
        self.neverbreak();
        self.s.offset(-self.ind);
        self.end();
    }

    // If `add_parens_if_empty` is true, then add parentheses `()` even if there are no arguments.
    fn print_modifier_call(
        &mut self,
        modifier: &'ast ast::Modifier<'ast>,
        add_parens_if_empty: bool,
    ) {
        let ast::Modifier { name, arguments } = modifier;
        self.print_path(name, false);
        if !arguments.is_empty() || add_parens_if_empty {
            self.print_call_args(
                arguments,
                ListFormat::compact().break_cmnts(),
                name.to_string().len(),
                false,
            );
        }
    }

    fn member_suffix_emits_break(&self, expr: &ast::Expr<'_>, member_expr: &ast::Expr<'_>) -> bool {
        match member_expr.kind {
            ast::ExprKind::Ident(_) | ast::ExprKind::Type(_) => false,
            ast::ExprKind::Index(..) if self.skip_index_break => false,
            _ if self
                .chained_named_call
                .is_some_and(|call| call.keep_inline && call.callee.contains(expr.span)) =>
            {
                false
            }
            // Don't add a break when accessing a field after a call with named args.
            // e.g., `_lzSend({_dstEid: x, ...}).guid` should keep `.guid`
            // on the same line as the closing `})`.
            // See: https://github.com/foundry-rs/foundry/issues/12399
            _ if is_call_with_named_args(&member_expr.kind) => false,
            _ => true,
        }
    }

    fn print_member_or_call_chain<F>(
        &mut self,
        child_expr: &'ast ast::Expr<'ast>,
        member_or_args: MemberOrCallArgs,
        print_suffix: F,
    ) where
        F: FnOnce(&mut Self),
    {
        fn member_depth(depth: usize, expr: &ast::Expr<'_>) -> usize {
            if let ast::ExprKind::Member(child, ..) = &expr.kind {
                member_depth(depth + 1, child)
            } else {
                depth
            }
        }

        let (mut extra_box, skip_cache) = (false, self.skip_index_break);
        let parent_is_chain = self.call_stack.last().copied().is_some_and(|call| call.is_chained());
        if !parent_is_chain {
            // Estimate sizes of callee and optional member
            let callee_size = get_callee_head_size(child_expr) + member_or_args.member_size();
            let expr_size = self.estimate_size(child_expr.span);

            let callee_fits_line = self.space_left() > callee_size + 1;
            let total_fits_line = self.space_left() > expr_size + member_or_args.size() + 2;
            let no_cmnt_or_mixed =
                self.peek_comment_before(child_expr.span.hi()).is_none_or(|c| c.style.is_mixed());

            // If call with options, add an extra box to prioritize breaking the call args.
            if self.call_with_opts_and_args {
                self.cbox(0);
                extra_box = true;
            }

            // Determine if this chain will add its own indentation
            let keep_chain_inline = self
                .chained_named_call
                .is_some_and(|call| call.keep_inline && call.callee.contains(child_expr.span));
            let chain_has_indent = !keep_chain_inline
                && (is_call_chain(&child_expr.kind, true)
                    || !(no_cmnt_or_mixed
                        || matches!(&child_expr.kind, ast::ExprKind::CallOptions(..)))
                    || !callee_fits_line
                    || (member_depth(0, child_expr) >= 2
                        && (!total_fits_line || member_or_args.has_comments())));

            // Start a new chain if needed
            if is_call_chain(&child_expr.kind, false) {
                self.call_stack.push(CallContext::chained(callee_size, chain_has_indent));
            }

            if chain_has_indent {
                self.s.cbox(self.ind);
            } else {
                self.skip_index_break = true;
                self.cbox(0);
            }
        }

        // Recursively print the child/prefix expression.
        self.print_expr(child_expr);

        // If an extra box was opened, close it
        if extra_box {
            self.end();
        }

        // Call the closure to print the suffix for the current link, with the calculated position.
        print_suffix(self);

        // If a chain was started, clean up the state and end the box.
        if !parent_is_chain {
            if is_call_chain(&child_expr.kind, false) {
                self.call_stack.pop();
            }
            self.end();
        }

        // Restore cache
        if self.skip_index_break {
            self.skip_index_break = skip_cache;
        }
    }

    fn print_call_args(
        &mut self,
        args: &'ast ast::CallArgs<'ast>,
        format: ListFormat,
        callee_size: usize,
        callee_suffix_can_break: bool,
    ) {
        let ast::CallArgs { span, ref kind } = *args;
        if self.handle_span(span, true) {
            return;
        }

        self.call_stack.push(CallContext::nested(callee_size));

        // Clear the binary expression cache before the call.
        let cache = self.binary_expr.take();

        match kind {
            ast::CallArgsKind::Unnamed(exprs) => {
                self.print_tuple(
                    exprs,
                    span.lo(),
                    span.hi(),
                    |this, e| this.print_expr(e),
                    get_span!(),
                    format,
                );
            }
            ast::CallArgsKind::Named(named_args) => {
                let without_ind =
                    self.call_stack.has_indented_parent_chain() && !callee_suffix_can_break;
                self.print_inside_parens(|state| {
                    state.print_named_args(named_args, span.hi(), without_ind)
                });
            }
        }

        // Restore the cache to continue with the current chain.
        self.binary_expr = cache;
        self.call_stack.pop();
    }

    fn print_named_args(
        &mut self,
        args: &'ast [ast::NamedArg<'ast>],
        pos_hi: BytePos,
        without_ind: bool,
    ) {
        let list_format = match (self.config.bracket_spacing, self.config.prefer_compact.calls()) {
            (false, true) => ListFormat::compact(),
            (false, false) => ListFormat::consistent(),
            (true, true) => ListFormat::compact().with_space(),
            (true, false) => ListFormat::consistent().with_space(),
        };

        self.word("{");
        // Use the start position of the first argument's name for comment processing.
        if let Some(first_arg) = args.first() {
            let list_lo = first_arg.name.span.lo();
            self.commasep(
                args,
                list_lo,
                pos_hi,
                // Closure to print a single named argument (`name: value`)
                |s, arg| {
                    s.cbox(0);
                    s.print_ident(&arg.name);
                    s.word(":");
                    if s.same_source_line(arg.name.span.hi(), arg.value.span.hi())
                        || !s.print_trailing_comment(arg.name.span.hi(), Some(arg.value.span.lo()))
                    {
                        s.nbsp();
                    }
                    s.print_comments(
                        arg.value.span.lo(),
                        CommentConfig::skip_ws().mixed_no_break().mixed_post_nbsp(),
                    );
                    s.print_expr(arg.value);
                    s.end();
                },
                |arg| arg.name.span.until(arg.value.span),
                list_format
                    .break_cmnts()
                    .break_single(true)
                    .without_ind(without_ind)
                    .with_delimiters(!self.call_with_opts_and_args),
            );
        } else if self.config.bracket_spacing {
            self.nbsp();
        }
        self.word("}");
    }

    /* --- Statements --- */
    /// Prints the given statement in the source code, handling formatting, inline documentation,
    /// trailing comments and layout logic for various statement kinds.
    fn print_stmt(&mut self, stmt: &'ast ast::Stmt<'ast>) {
        self.print_stmt_bound(stmt, None);
    }

    /// Prints a statement with a bounded trailing-comment scan.
    fn print_stmt_bound(&mut self, stmt: &'ast ast::Stmt<'ast>, next_pos: Option<BytePos>) {
        let ast::Stmt { span, ref kind, .. } = *stmt;

        // Handle disabled statements.
        self.print_comments(span.lo(), CommentConfig::default());
        self.skip_cr_before_disabled(span);
        if self.handle_span(span, true) {
            self.print_trailing_comment_no_break(stmt.span.hi(), next_pos);
            return;
        }
        if self.is_copied_without_braces(stmt) {
            self.copy_span(span);
            self.print_trailing_comment_no_break(span.hi(), next_pos);
            return;
        }

        // return statements can't have a preceding comment in the same line.
        let force_break = matches!(kind, ast::StmtKind::Return(..))
            && self.peek_comment_before(span.lo()).is_some_and(|cmnt| cmnt.style.is_mixed());

        match kind {
            ast::StmtKind::Assembly(ast::StmtAssembly { dialect, flags, block }) => {
                self.print_assembly_stmt(span, dialect, flags, block)
            }
            ast::StmtKind::DeclSingle(var) => self.print_var(var, true),
            ast::StmtKind::DeclMulti(vars, init_expr) => {
                self.print_multi_decl_stmt(span, vars, init_expr)
            }
            ast::StmtKind::Block(block) => {
                let brace = span.with_hi(span.lo() + BytePos(1));
                if self.inline_config.is_disabled(brace) {
                    self.copy_head_and_print_block(brace, block, span.hi());
                } else {
                    self.print_block(block, span);
                }
            }
            ast::StmtKind::Break => self.word("break"),
            ast::StmtKind::Continue => self.word("continue"),
            ast::StmtKind::DoWhile(body, cond) => {
                let while_pos =
                    self.find_uncommented_char(body.span.between(cond.span), 'w').unwrap();
                let close_paren =
                    self.find_uncommented_char(span.with_lo(cond.span.hi()), ')').unwrap();
                let tail = Span::new(while_pos, close_paren + BytePos(1));
                let is_tail_disabled = self.inline_config.is_partially_disabled(tail);
                if !self.print_disabled_head(span.lo(), body) {
                    self.print_word_at(span.lo(), "do ");
                    // Comments before `while` move into the body, unless a part of the source from
                    // the end of the body to the end of the statement is disabled.
                    let end = span.with_lo(body.span.hi() - BytePos(1));
                    let body_hi = if self.inline_config.is_partially_disabled(end) {
                        body.span.hi()
                    } else {
                        cond.span.lo()
                    };
                    self.print_stmt_as_block(body, body_hi, false);
                }
                if is_tail_disabled {
                    self.print_gap_before_copy(Span::new(body.span.hi(), while_pos));
                    self.copy_span(tail);
                } else {
                    self.print_comments_after_block(body.span.hi(), while_pos);
                    self.print_if_cond("while", while_pos, cond, cond.span.hi());
                }
            }
            ast::StmtKind::Emit(path, args) => {
                self.print_emit_or_revert(span.lo(), "emit", path, args)
            }
            ast::StmtKind::Expr(expr) => self.print_expr(expr),
            ast::StmtKind::For { .. } => self.print_for_stmt(stmt),
            ast::StmtKind::If(..) => self.print_if_stmt(stmt),
            ast::StmtKind::Return(expr) => self.print_return_stmt(span.lo(), force_break, expr),
            ast::StmtKind::Revert(path, args) => {
                self.print_emit_or_revert(span.lo(), "revert", path, args)
            }
            ast::StmtKind::Try(ast::StmtTry { expr, clauses }) => {
                self.print_try_stmt(span.lo(), expr, clauses)
            }
            ast::StmtKind::UncheckedBlock(block) => {
                let brace_pos = self.find_opening_brace(span).unwrap();
                let head = span.with_hi(brace_pos + BytePos(1));
                if self.inline_config.is_partially_disabled(head) {
                    self.copy_head_and_print_block(head, block, span.hi());
                } else {
                    self.print_word_at(span.lo(), "unchecked ");
                    self.cursor.advance_to(brace_pos, true);
                    self.print_block(block, span);
                }
            }
            ast::StmtKind::While(cond, body) => {
                // Check if blocks should be inlined and update cache if necessary
                let inline = self.is_single_line_block(stmt);
                if !inline.is_cached && self.single_line_stmt.is_none() {
                    self.single_line_stmt = Some(inline.outcome);
                }

                // Print while cond and its statement
                if !self.print_disabled_head(span.lo(), body) {
                    self.print_if_cond("while", span.lo(), cond, body.span.lo());
                    self.nbsp();
                    self.print_stmt_as_block(body, body.span.hi(), inline.outcome);
                }

                // Clear cache if necessary
                if !inline.is_cached && self.single_line_stmt.is_some() {
                    self.single_line_stmt = None;
                }
            }
            ast::StmtKind::Placeholder => self.word("_"),
        }
        if stmt_needs_semi(kind) {
            self.neverbreak(); // semicolon shouldn't account for linebreaks
            self.word(";");
            self.cursor.advance_to(span.hi(), true);
        }
        // print comments without breaks, as those are handled by the caller.
        let ends_with_line_comment = self
            .comments
            .iter()
            .take_while(|cmnt| cmnt.pos() < stmt.span.hi())
            .filter(|cmnt| !cmnt.style.is_blank())
            .last()
            .is_some_and(|cmnt| {
                cmnt.style.is_trailing() && matches!(cmnt.kind, ast::CommentKind::Line)
            });
        self.print_comments(
            stmt.span.hi(),
            CommentConfig::skip_trailing_ws()
                .trailing_no_break()
                .mixed_no_break()
                .mixed_prev_space(),
        );
        if ends_with_line_comment && self.peek_comment().is_some() {
            self.hardbreak_if_not_bol();
        }
        self.print_trailing_comment_no_break(stmt.span.hi(), next_pos);
    }

    /// Prints an `assembly` statement, including optional dialect and flags,
    /// followed by its Yul block.
    fn print_assembly_stmt(
        &mut self,
        span: Span,
        dialect: &'ast Option<ast::StrLit>,
        flags: &'ast [ast::StrLit],
        block: &'ast ast::yul::Block<'ast>,
    ) {
        _ = self.handle_span(self.cursor.span(span.lo()), false);
        if !self.handle_span(span.until(block.span), false) {
            self.cursor.advance_to(span.lo(), true);
            self.print_word("assembly "); // 9 chars
            if let Some(dialect) = dialect {
                self.print_ast_str_lit(dialect);
                self.print_sep(Separator::Nbsp);
            }
            if !flags.is_empty() {
                self.print_tuple(
                    flags,
                    span.lo(),
                    block.span.lo(),
                    Self::print_ast_str_lit,
                    get_span!(),
                    ListFormat::consistent(),
                );
                self.print_sep(Separator::Nbsp);
            }
        }
        self.print_yul_block(block, block.span, false, 9);
    }

    /// Prints a multiple-variable declaration with a single initializer expression,
    /// formatted as a tuple-style assignment (e.g., `(a, b) = foo();`).
    fn print_multi_decl_stmt(
        &mut self,
        span: Span,
        vars: &'ast BoxSlice<'ast, SpannedOption<ast::VariableDefinition<'ast>>>,
        init_expr: &'ast ast::Expr<'ast>,
    ) {
        // Like the head of a statement, the variables are copied if a part is disabled.
        let head = span.until(init_expr.span);
        if self.inline_config.is_partially_disabled(head) {
            self.copy_span(head);
            self.print_expr(init_expr);
            return;
        }

        let space_left = self.space_left();

        self.s.ibox(self.ind);
        self.s.ibox(-self.ind);
        self.print_tuple(
            vars,
            span.lo(),
            init_expr.span.lo(),
            |this, var| match var {
                SpannedOption::Some(var) => this.print_var(var, true),
                SpannedOption::None(span) => {
                    this.print_comments(span.hi(), CommentConfig::skip_ws().mixed_no_break_post());
                }
            },
            |var| match var {
                SpannedOption::Some(var) => var.span,
                // Manually handled by printing the comment when `None`
                SpannedOption::None(..) => Span::DUMMY,
            },
            ListFormat::consistent(),
        );
        self.end();
        let vars_hi = match vars.last() {
            Some(SpannedOption::Some(var)) => var.span.hi(),
            Some(SpannedOption::None(span)) => span.hi(),
            None => span.lo(),
        };
        let eq_pos = self.find_uncommented_char(Span::new(vars_hi, init_expr.span.lo()), '=');
        self.print_word_at(eq_pos.unwrap(), " =");

        if self.estimate_size(init_expr.span) + self.config.tab_width
            <= std::cmp::max(space_left, self.space_left())
        {
            self.print_sep(Separator::Space);
            self.ibox(0);
        } else {
            self.print_sep(Separator::Nbsp);
            self.neverbreak();
            self.s.ibox(-self.ind);
        }
        self.print_expr(init_expr);
        self.end();
        self.end();
    }

    /// Prints a `for` loop statement, including its initializer, condition,
    /// increment expression, and loop body, with formatting and spacing.
    fn print_for_stmt(&mut self, stmt: &'ast ast::Stmt<'ast>) {
        let ast::StmtKind::For { init, cond, next, body } = &stmt.kind else { unreachable!() };
        let span = stmt.span;
        let inline = self.is_single_line_block(stmt);
        let set_inline_cache = self.single_line_stmt.is_none();
        if set_inline_cache {
            self.single_line_stmt = Some(inline.outcome);
        }

        self.cbox(0);
        if self.print_disabled_head(span.lo(), body) {
            self.end();
            if set_inline_cache {
                self.single_line_stmt = None;
            }
            return;
        }
        self.s.ibox(self.ind);
        let open_paren = self.find_uncommented_char(span, '(').unwrap();
        self.print_word_at(span.lo(), "for");
        if self
            .print_comments(
                open_paren,
                CommentConfig::skip_ws().mixed_prev_space().mixed_post_nbsp(),
            )
            .is_none()
        {
            self.nbsp();
        }
        self.cursor.advance_to(open_paren, true);
        self.print_word("(");
        let init_has_leading_comment =
            init.as_ref().is_some_and(|stmt| self.peek_comment_before(stmt.span.lo()).is_some());
        if !init_has_leading_comment {
            self.zerobreak();
        }

        // Print init.
        self.s.cbox(0);
        let init_trailing_comment = match init {
            Some(init_stmt) => {
                let has_trailing_comment = cond.as_ref().is_some_and(|cond| {
                    self.comments
                        .iter()
                        .skip_while(|cmnt| cmnt.pos() < init_stmt.span.hi())
                        .take_while(|cmnt| cmnt.pos() < cond.span.lo())
                        .any(|cmnt| cmnt.style.is_trailing())
                });
                self.print_stmt_bound(init_stmt, Some(init_stmt.span.hi()));
                has_trailing_comment
            }
            None => {
                self.print_word(";");
                false
            }
        };

        // Print condition.
        match cond {
            Some(cond_expr) => {
                if init_trailing_comment {
                    self.hardbreak_if_not_bol();
                }
                self.print_sep(Separator::Space);
                self.print_expr(cond_expr);
            }
            None => self.zerobreak(),
        }
        self.print_word(";");

        // Print next clause.
        match next {
            Some(next_expr) => {
                self.space();
                self.print_expr(next_expr);
            }
            None => self.zerobreak(),
        }

        // Close head.
        self.break_offset_if_not_bol(0, -self.ind, false);
        self.end();
        self.print_word(") ");
        self.neverbreak();
        self.end();

        // Print comments and body.
        self.print_comments(body.span.lo(), CommentConfig::skip_ws());
        let leaf = if let ast::StmtKind::Block(block) = &body.kind {
            block.stmts.first()
        } else {
            Some(&**body)
        };
        let inline_assignments = self.inline_assignments;
        // Only the measured leaf body is certified flat; nested headers may still wrap.
        if inline.outcome
            && leaf.is_some_and(|stmt| {
                matches!(
                    stmt.kind,
                    ast::StmtKind::Expr(_)
                        | ast::StmtKind::Return(_)
                        | ast::StmtKind::Emit(..)
                        | ast::StmtKind::Revert(..)
                )
            })
        {
            self.inline_assignments = true;
        }
        self.print_stmt_as_block(body, span.hi(), inline.outcome);
        self.inline_assignments = inline_assignments;
        self.end();
        if set_inline_cache {
            self.single_line_stmt = None;
        }
    }

    /// Prints an `if` statement, including its condition, `then` block, and any chained
    /// `else` or `else if` branches, handling inline formatting decisions and comments.
    fn print_if_stmt(&mut self, stmt: &'ast ast::Stmt<'ast>) {
        let ast::StmtKind::If(cond, then, els_opt) = &stmt.kind else { unreachable!() };
        let span = stmt.span;
        // Check if blocks should be inlined and update cache if necessary
        let inline = self.is_single_line_block(stmt);
        let set_inline_cache = self.single_line_stmt.is_none();
        if set_inline_cache {
            self.single_line_stmt = Some(inline.outcome);
        }

        self.cbox(0);
        self.ibox(0);
        // Print if stmt
        self.print_if_no_else(span.lo(), cond, then, inline.outcome);

        // Print else (if) stmts, if any
        let mut prev_then = then;
        let mut current_else = els_opt.as_deref();
        while let Some(els) = current_else {
            let then_hi = prev_then.span.hi();
            let copied_else = self.disabled_else_pos(prev_then, current_else);
            current_else = None;
            if let ast::StmtKind::If(_, then, next_else) = &els.kind {
                prev_then = then;
                current_else = next_else.as_deref();
            }

            if let Some(else_pos) = copied_else {
                self.print_gap_before_copy(Span::new(then_hi, else_pos));
                let body = if let ast::StmtKind::If(_, then, _) = &els.kind { then } else { els };
                self.print_disabled_head(else_pos, body);
                continue;
            }

            self.print_comments_after_block(then_hi, els.span.lo());
            self.ibox(0);
            let else_pos = self.find_uncommented_char(Span::new(then_hi, els.span.lo()), 'e');
            self.print_word_at(else_pos.unwrap(), "else ");
            match &els.kind {
                ast::StmtKind::If(cond, then, _) => {
                    self.print_if_no_else(els.span.lo(), cond, then, inline.outcome);
                }
                _ => {
                    self.print_stmt_as_block(els, span.hi(), inline.outcome);
                    self.end(); // end ibox for final else
                }
            }
        }
        self.end();

        // Clear inline cache if we set it earlier.
        if set_inline_cache {
            self.single_line_stmt = None;
        }
    }

    /// Prints the comments between a block that ends at `lo` and the keyword that continues its
    /// statement, which is at or after `pos`, and separates the keyword from the block.
    fn print_comments_after_block(&mut self, lo: BytePos, pos: BytePos) {
        if self.ends_with('}') && !self.is_copied_past(lo) {
            // If there are comments with line breaks, don't add spaces to mixed comments
            if self.has_comment_before_with(pos, |cmnt| !cmnt.style.is_mixed()) {
                // If last comment is miced, ensure line break
                if self
                    .print_comments(pos, CommentConfig::skip_ws().mixed_no_break())
                    .is_some_and(|cmnt| cmnt.is_mixed())
                {
                    self.hardbreak();
                }
            }
            // Otherwise, ensure a non-breaking space is added
            else if self
                .print_comments(
                    pos,
                    CommentConfig::skip_ws().mixed_no_break().mixed_prev_space().mixed_post_nbsp(),
                )
                .is_none()
            {
                self.nbsp();
            }
        } else {
            self.hardbreak_if_not_bol();
            if self
                .print_comments(pos, CommentConfig::skip_ws())
                .is_some_and(|cmnt| cmnt.is_mixed())
            {
                self.hardbreak();
            };
        }
    }

    /// Returns `true` if the source after `pos` was copied as well, which can end in a line
    /// comment.
    fn is_copied_past(&self, pos: BytePos) -> bool {
        self.copied.is_some_and(|copied| copied.lo() <= pos && pos < copied.hi())
    }

    /// Like [`Self::print_comments_after_block`], for a keyword that is copied. `gap` is the source
    /// between the block and the keyword.
    fn print_gap_before_copy(&mut self, gap: Span) {
        if self.is_on_copied_line(gap.hi()) || self.is_gap_copied(gap.hi()) {
            // The keyword is copied together with the gap.
        } else if self.peek_comment_before(gap.hi()).is_some()
            && self.inline_config.is_disabled(gap)
        {
            self.copy_span(gap);
        } else {
            self.print_comments_after_block(gap.lo(), gap.hi());
        }
    }

    /// Returns the position of `else` if any part of the head that it starts is disabled.
    fn disabled_else_pos(
        &self,
        then: &ast::Stmt<'_>,
        els: Option<&ast::Stmt<'_>>,
    ) -> Option<BytePos> {
        let els = els?;
        let pos = self.find_uncommented_char(then.span.between(els.span), 'e').unwrap();
        let body = if let ast::StmtKind::If(_, then, _) = &els.kind { then } else { els };
        self.has_disabled_head(pos, body).then_some(pos)
    }

    /// Prints a `return` statement, optionally including a return expression.
    /// Handles spacing, line breaking, and formatting.
    fn print_return_stmt(
        &mut self,
        pos: BytePos,
        force_break: bool,
        expr: &'ast Option<&mut ast::Expr<'ast>>,
    ) {
        if force_break {
            self.hardbreak_if_not_bol();
        }

        let space_left = self.space_left();
        let expr_size = expr.as_ref().map_or(0, |expr| self.estimate_size(expr.span));

        // `return ' + expr + ';'
        let overflows = space_left < 8 + expr_size;
        let fits_alone = space_left > expr_size;

        if let Some(expr) = expr {
            let is_simple = matches!(expr.kind, ast::ExprKind::Lit(..) | ast::ExprKind::Ident(..));
            self.return_bin_expr = is_binary_expr(&expr.kind);
            // Let a commented operator chain choose its own breaks. Moving a comment across an
            // operator can change the flattened source width on the next formatting pass.
            let allow_break = overflows
                && fits_alone
                && !(self.return_bin_expr
                    && self.peek_comment_between(expr.span.lo(), expr.span.hi()).is_some());
            self.s.ibox(if is_simple || allow_break { self.ind } else { 0 });

            self.print_word_at(pos, "return");

            match self.print_comments(
                expr.span.lo(),
                CommentConfig::skip_ws().mixed_no_break().mixed_prev_space().mixed_post_nbsp(),
            ) {
                Some(_) if !is_simple => self.s.offset(self.ind),
                None => self.print_sep(Separator::SpaceOrNbsp(allow_break)),
                _ => {}
            }

            self.print_expr(expr);
            self.end();
            self.return_bin_expr = false;
        } else {
            self.print_word_at(pos, "return");
        }
    }

    /// Prints a `try` statement along with its associated `catch` clauses,
    /// following Solidity's `try ... returns (...) { ... } catch (...) { ... }` syntax.
    fn print_try_stmt(
        &mut self,
        pos: BytePos,
        expr: &'ast ast::Expr<'ast>,
        clauses: &'ast [ast::TryCatchClause<'ast>],
    ) {
        self.cbox(0);
        if let Some((first, other)) = clauses.split_first() {
            // Print the 'try' clause
            let ast::TryCatchClause { args, block, span: try_span, .. } = first;
            let head = Span::new(pos, block.span.lo() + BytePos(1));
            if self.inline_config.is_partially_disabled(head) {
                self.copy_head_and_print_block(head, block, try_span.hi());
            } else {
                self.cbox(0);
                self.ibox(0);
                self.print_word_at(pos, "try ");
                self.print_comments(expr.span.lo(), CommentConfig::skip_ws());
                self.print_expr(expr);

                // Print comments.
                self.print_comments(
                    args.first().map(|p| p.span.lo()).unwrap_or_else(|| expr.span.lo()),
                    CommentConfig::skip_ws(),
                );
                if !self.is_beginning_of_line() {
                    self.nbsp();
                }

                if args.is_empty() {
                    self.end();
                } else {
                    let returns_pos = self.find_uncommented_char(expr.span.between(args.span), 'r');
                    self.print_word_at(returns_pos.unwrap(), "returns ");
                    self.print_word("(");
                    self.zerobreak();
                    self.end();
                    let span = args.span.with_hi(block.span.lo());
                    self.commasep(
                        args,
                        span.lo(),
                        span.hi(),
                        |fmt, var| fmt.print_var(var, false),
                        get_span!(),
                        ListFormat::compact().with_delimiters(false),
                    );
                    self.print_word(")");
                    self.nbsp();
                }
                if block.is_empty() {
                    self.print_block(block, *try_span);
                    self.end();
                } else {
                    self.print_word("{");
                    self.end();
                    self.neverbreak();
                    self.print_trailing_comment_no_break(try_span.lo(), None);
                    self.print_block_without_braces(block, try_span.hi(), Some(self.ind));
                    self.print_closing_brace(try_span.hi());
                }
            }

            let mut skip_ind = false;
            if self.print_trailing_comment(try_span.hi(), other.first().map(|c| c.span.lo())) {
                // if a trailing comment is printed at the very end, we have to manually
                // adjust the offset to avoid having a double break.
                if !other.first().is_some_and(|c| self.is_on_copied_line(c.span.lo())) {
                    self.break_offset_if_not_bol(0, self.ind, false);
                }
                skip_ind = true;
            };

            let mut prev_block_multiline = self.is_multiline_block(block, false, true);

            // Handle 'catch' clauses
            let mut prev_hi = try_span.hi();
            for (pos, ast::TryCatchClause { name, args, block, span: catch_span }) in
                other.iter().delimited()
            {
                let current_block_multiline = self.is_multiline_block(block, false, true);
                let head = Span::new(catch_span.lo(), block.span.lo() + BytePos(1));
                let gap = Span::new(prev_hi, catch_span.lo());
                prev_hi = catch_span.hi();
                // A clause that starts within a disabled line stays on that line.
                if self.inline_config.is_partially_disabled(head)
                    && self.inline_config.is_disabled(gap)
                    && self.same_source_line(gap.lo(), gap.hi())
                    && self.ends_with('}')
                {
                    self.copy_head_and_print_block(gap.to(head), block, catch_span.hi());
                    prev_block_multiline = current_block_multiline;
                    continue;
                }

                if !pos.is_first || !skip_ind {
                    if (pos.is_first && block.is_empty() && is_call_with_named_args(&expr.kind))
                        || (prev_block_multiline && (current_block_multiline || pos.is_last))
                    {
                        self.nbsp();
                    } else {
                        self.space();
                        if !current_block_multiline {
                            self.s.offset(self.ind);
                        }
                    }
                }
                self.s.ibox(self.ind);
                self.print_comments(
                    catch_span.lo(),
                    CommentConfig::skip_ws().mixed_no_break().mixed_post_nbsp(),
                );

                if self.inline_config.is_partially_disabled(head) {
                    self.end();
                    self.copy_head_and_print_block(head, block, catch_span.hi());
                    prev_block_multiline = current_block_multiline;
                    continue;
                }

                self.print_word_at(catch_span.lo(), "catch ");
                if !args.is_empty() {
                    self.print_comments(
                        args[0].span.lo(),
                        CommentConfig::skip_ws().mixed_no_break().mixed_post_nbsp(),
                    );
                    if let Some(name) = name {
                        self.print_ident(name);
                    }
                    self.print_parameter_list(
                        args,
                        args.span.with_hi(block.span.lo()),
                        ListFormat::inline(),
                    );
                    self.nbsp();
                }
                self.print_word("{");
                self.end();
                if !block.is_empty() {
                    self.print_trailing_comment_no_break(catch_span.lo(), None);
                }
                self.print_block_without_braces(block, catch_span.hi(), Some(self.ind));
                self.print_closing_brace(catch_span.hi());

                prev_block_multiline = current_block_multiline;
            }
        }
        self.end();
    }

    fn print_if_no_else(
        &mut self,
        if_pos: BytePos,
        cond: &'ast ast::Expr<'ast>,
        then: &'ast ast::Stmt<'ast>,
        inline: bool,
    ) {
        if self.has_disabled_head(if_pos, then) {
            self.end();
            let _ = self.print_disabled_head(if_pos, then);
            return;
        }
        self.print_if_cond("if", if_pos, cond, then.span.lo());
        // if empty block without comments, ensure braces are inlined
        if let ast::StmtKind::Block(block) = &then.kind
            && block.is_empty()
            && self.peek_comment_before(then.span.hi()).is_none()
        {
            self.neverbreak();
            self.nbsp();
        } else if inline
            && is_call(&cond.kind)
            && matches!(
                self.config.single_line_statement_blocks,
                config::SingleLineBlockStyle::Preserve
            )
        {
            // Keep the body beside a wrapped call condition so Preserve sees the same
            // layout on the next pass.
            self.nbsp();
        } else {
            self.space();
        }
        self.cursor.advance_to(then.span.lo(), true);
        self.end();
        self.print_stmt_as_block(then, then.span.hi(), inline);
        self.cursor.advance_to(then.span.hi(), true);
    }

    fn print_if_cond(
        &mut self,
        kw: &'static str,
        kw_pos: BytePos,
        cond: &'ast ast::Expr<'ast>,
        pos_hi: BytePos,
    ) {
        self.print_word_at(kw_pos, kw);
        self.print_word_at(kw_pos + BytePos(kw.len() as u32), " ");
        self.print_tuple(
            std::slice::from_ref(cond),
            cond.span.lo(),
            pos_hi,
            Self::print_expr,
            get_span!(),
            ListFormat::compact().break_cmnts().break_single(is_binary_expr(&cond.kind)),
        );
    }

    /// Returns the bodies of a control flow statement, including those of an `else if` chain.
    fn stmt_bodies<'a, 'b>(stmt: &'a ast::Stmt<'b>) -> Vec<&'a ast::Stmt<'b>> {
        let mut bodies = vec![];
        let mut next = Some(stmt);
        while let Some(stmt) = next.take() {
            match &stmt.kind {
                ast::StmtKind::If(_, then, els) => {
                    bodies.push(&**then);
                    next = els.as_deref();
                }
                ast::StmtKind::While(_, body)
                | ast::StmtKind::DoWhile(body, _)
                | ast::StmtKind::For { body, .. }
                    if bodies.is_empty() =>
                {
                    bodies.push(&**body);
                }
                _ if !bodies.is_empty() => bodies.push(stmt),
                _ => {}
            }
        }
        bodies
    }

    /// Returns `true` if a control flow statement is copied as a whole.
    ///
    /// This is the case if a part outside of its bodies is disabled and a body has no braces, as
    /// nothing separates the copied source from the rest of the statement then. It also applies to
    /// a statement whose body is copied for this reason.
    fn is_copied_without_braces(&self, stmt: &ast::Stmt<'_>) -> bool {
        if !self.inline_config.is_partially_disabled(stmt.span) {
            return false;
        }
        let bodies = Self::stmt_bodies(stmt);
        let mut unbraced =
            bodies.iter().filter(|body| !matches!(body.kind, ast::StmtKind::Block(_))).peekable();
        unbraced.peek().is_some()
            && (self.has_disabled_part_outside(stmt, &bodies)
                || unbraced.any(|body| self.is_copied_without_braces(body)))
    }

    /// Returns `true` if any part of a statement outside of its `bodies` is disabled.
    fn has_disabled_part_outside(&self, stmt: &ast::Stmt<'_>, bodies: &[&ast::Stmt<'_>]) -> bool {
        let mut lo = stmt.span.lo();
        for body in bodies {
            if self.has_disabled_head(lo, body) {
                return true;
            }
            lo = body.span.hi();
        }
        lo < stmt.span.hi() && self.inline_config.is_partially_disabled(stmt.span.with_lo(lo))
    }

    /// Returns `true` if any part of the head of a statement is disabled.
    ///
    /// The head goes from its keyword at `lo` to the first byte of its body.
    fn has_disabled_head(&self, lo: BytePos, body: &ast::Stmt<'_>) -> bool {
        self.inline_config.is_partially_disabled(Span::new(lo, body.span.lo() + BytePos(1)))
    }

    /// Prints a statement head and its body if any part of the head is disabled, and returns
    /// whether it did.
    ///
    /// Such a head is copied as a whole, up to the opening brace. Formatting the other part would
    /// move comments and line breaks, and with them the lines that a directive disables.
    fn print_disabled_head(&mut self, lo: BytePos, body: &'ast ast::Stmt<'ast>) -> bool {
        // A statement with a disabled head and a body without braces is copied as a whole.
        let ast::StmtKind::Block(block) = &body.kind else { return false };
        if !self.has_disabled_head(lo, body) {
            return false;
        }
        let inline_parent = self.single_line_stmt.take();
        let head = Span::new(lo, body.span.lo() + BytePos(1));
        self.copy_head_and_print_block(head, block, body.span.hi());
        self.cursor.advance_to(body.span.hi(), true);
        self.single_line_stmt = inline_parent;
        true
    }

    /// Copies a head that ends with an opening brace, and prints the block after it.
    fn copy_head_and_print_block(
        &mut self,
        head: Span,
        block: &'ast [ast::Stmt<'ast>],
        pos_hi: BytePos,
    ) {
        if self.inline_config.is_disabled(Span::new(head.hi() - BytePos(1), pos_hi)) {
            self.copy_span(head.with_hi(pos_hi));
            self.cursor.advance_to(pos_hi, true);
            return;
        }
        self.copy_span(head);
        self.print_block_without_braces(block, pos_hi, Some(self.ind));
        self.print_closing_brace(pos_hi);
    }

    fn print_emit_or_revert(
        &mut self,
        pos: BytePos,
        kw: &'static str,
        path: &'ast ast::PathSlice,
        args: &'ast ast::CallArgs<'ast>,
    ) {
        self.print_word_at(pos, kw);
        if self
            .print_comments(
                path.span().lo(),
                CommentConfig::skip_ws().mixed_no_break().mixed_prev_space().mixed_post_nbsp(),
            )
            .is_none()
        {
            self.print_word_at(pos + BytePos(kw.len() as u32), " ");
        };
        self.s.cbox(0);
        self.emit_or_revert = path.segments().len() > 1;
        self.print_path(path, false);
        let format = if self.config.prefer_compact.calls() {
            ListFormat::compact()
        } else {
            ListFormat::consistent()
        };
        self.print_call_args(args, format.break_cmnts(), path.to_string().len(), false);
        self.emit_or_revert = false;
        self.end();
    }

    fn print_block(&mut self, block: &'ast [ast::Stmt<'ast>], span: Span) {
        self.print_block_inner(
            block,
            BlockFormat::Regular,
            Self::print_stmt,
            |b| b.span,
            span.hi(),
        );
    }

    fn print_block_without_braces(
        &mut self,
        block: &'ast [ast::Stmt<'ast>],
        pos_hi: BytePos,
        offset: Option<isize>,
    ) {
        self.print_block_inner(
            block,
            BlockFormat::NoBraces(offset),
            Self::print_stmt,
            |b| b.span,
            pos_hi,
        );
    }

    /// Collects the starts of the copied source in the statements of a function body.
    fn collect_copied_starts(&mut self, stmts: &[ast::Stmt<'_>]) {
        for stmt in stmts {
            if self.starts_with_copy(stmt) {
                self.copied_starts.push(stmt.span.lo());
            }
            match &stmt.kind {
                ast::StmtKind::Block(block) | ast::StmtKind::UncheckedBlock(block) => {
                    self.collect_copied_starts(block);
                }
                ast::StmtKind::While(_, body) | ast::StmtKind::For { body, .. } => {
                    self.collect_copied_starts(std::slice::from_ref(body));
                }
                ast::StmtKind::DoWhile(body, cond) => {
                    self.collect_copied_starts(std::slice::from_ref(body));
                    let tail = body.span.between(cond.span);
                    let while_pos = self.find_uncommented_char(tail, 'w').unwrap();
                    if self.inline_config.is_partially_disabled(stmt.span.with_lo(while_pos)) {
                        self.copied_starts.push(while_pos);
                    }
                }
                ast::StmtKind::If(_, then, els) => {
                    self.collect_copied_starts(std::slice::from_ref(then));
                    self.copied_starts.extend(self.disabled_else_pos(then, els.as_deref()));
                    if let Some(els) = els {
                        self.collect_copied_starts(std::slice::from_ref(els));
                    }
                }
                ast::StmtKind::Try(ast::StmtTry { clauses, .. }) => {
                    for (i, ast::TryCatchClause { block, span, .. }) in clauses.iter().enumerate() {
                        let head = span.with_hi(block.span.lo() + BytePos(1));
                        if i > 0 && self.inline_config.is_partially_disabled(head) {
                            self.copied_starts.push(span.lo());
                        }
                        self.collect_copied_starts(block);
                    }
                }
                _ => {}
            }
        }
    }

    /// Returns `true` if the source of a statement is copied at least up to its body or
    /// initializer.
    fn starts_with_copy(&self, stmt: &ast::Stmt<'_>) -> bool {
        if self.inline_config.is_disabled(stmt.span) || self.is_copied_without_braces(stmt) {
            return true;
        }
        let head_hi = match &stmt.kind {
            ast::StmtKind::If(_, body, _)
            | ast::StmtKind::While(_, body)
            | ast::StmtKind::DoWhile(body, _)
            | ast::StmtKind::For { body, .. } => body.span.lo() + BytePos(1),
            ast::StmtKind::UncheckedBlock(_) => {
                self.find_opening_brace(stmt.span).unwrap() + BytePos(1)
            }
            ast::StmtKind::Try(ast::StmtTry { clauses, .. }) => {
                clauses[0].block.span.lo() + BytePos(1)
            }
            ast::StmtKind::DeclMulti(_, init) => init.span.lo(),
            ast::StmtKind::DeclSingle(ast::VariableDefinition {
                name: Some(name),
                initializer,
                ..
            }) => initializer.as_ref().map_or(name.span.hi(), |init| init.span.lo()),
            _ => return false,
        };
        self.inline_config.is_partially_disabled(stmt.span.with_hi(head_hi))
    }

    // Body of a if/loop.
    fn print_stmt_as_block(&mut self, stmt: &'ast ast::Stmt<'ast>, pos_hi: BytePos, inline: bool) {
        // The head that is printed before the body can leave the cursor past its start.
        if self.cursor.enabled && self.cursor.pos > stmt.span.lo() {
            self.cursor.pos = stmt.span.lo();
        }
        if self.handle_span(stmt.span, false) {
            return;
        }

        let stmts = if let ast::StmtKind::Block(stmts) = &stmt.kind {
            stmts
        } else {
            std::slice::from_ref(stmt)
        };

        // Solidity only permits variable declarations inside braces, even when a parent's
        // cached inline decision would otherwise remove them.
        if inline
            && stmts.len() == 1
            && !matches!(stmts[0].kind, ast::StmtKind::DeclSingle(_) | ast::StmtKind::DeclMulti(..))
        {
            self.neverbreak();
            self.print_block_without_braces(stmts, pos_hi, None);
        } else {
            // Reset cache for nested (child) stmts within this (parent) block.
            let inline_parent = self.single_line_stmt.take();

            if matches!(stmt.kind, ast::StmtKind::Block(_)) {
                self.print_word("{");
                self.print_block_without_braces(stmts, pos_hi, Some(self.ind));
                self.print_closing_brace(stmt.span.hi());
            } else {
                // These braces are not in the source, so they do not move the cursor.
                self.word("{");
                self.print_block_without_braces(stmts, pos_hi, Some(self.ind));
                self.word("}");
                // Nothing after this brace continues the source copied before it.
                self.cursor.enabled = true;
            }

            // Restore cache for the rest of stmts within the same height.
            self.single_line_stmt = inline_parent;
        }
    }

    /// Determines whether a statement body can be inlined and whether the decision came from
    /// the parent cache.
    fn is_single_line_block(&mut self, stmt: &'ast ast::Stmt<'ast>) -> Decision {
        let (cond, then, els_opt) = match &stmt.kind {
            ast::StmtKind::If(cond, then, els) => (cond.span, &**then, els.as_deref()),
            ast::StmtKind::While(cond, body) => (cond.span, &**body, None),
            ast::StmtKind::For { init, cond, next, body } => {
                (Self::for_header_span(stmt.span, init, cond, next), &**body, None)
            }
            _ => unreachable!(),
        };
        // Dangling-else guard runs before the cache check so an inlined parent can't
        // coerce this `if` into dropping braces and rebinding its `else`.
        if Self::then_block_can_capture_trailing_else(then, els_opt.is_some()) {
            return Decision { outcome: false, is_cached: false };
        }

        // A head that is copied keeps the braces of its body.
        if self.has_disabled_part_outside(stmt, &Self::stmt_bodies(stmt)) {
            return Decision { outcome: false, is_cached: false };
        }

        // Block comments can move across statement terminators when printed. Inspect the
        // whole body before inheriting a parent's decision, so both passes retain its braces.
        if self.peek_comment_between(stmt.span.lo(), then.span.lo()).is_some()
            || self.has_comment_before_with(stmt.span.hi(), |comment| {
                comment.pos() >= stmt.span.lo() && matches!(comment.kind, ast::CommentKind::Block)
            })
        {
            return Decision { outcome: false, is_cached: false };
        }

        // If a decision is already cached from a parent, use it directly.
        if let Some(cached_decision) = self.single_line_stmt {
            return Decision { outcome: cached_decision, is_cached: true };
        }

        // Reject source layouts that Preserve must retain before measuring normalized output.
        let then_span = Self::inline_stmt_span(then);
        if matches!(self.config.single_line_statement_blocks, config::SingleLineBlockStyle::Multi)
            || (matches!(
                self.config.single_line_statement_blocks,
                config::SingleLineBlockStyle::Preserve
            ) && (self.is_stmt_in_new_line(cond, then)
                || !self.same_source_line(then_span.lo(), then_span.hi())))
            || self.is_multiline_block_stmt(then, true)
        {
            return Decision { outcome: false, is_cached: false };
        }

        // If no decision was made, estimate the length to be formatted.
        // NOTE: conservative check -> worst-case scenario is formatting as multi-line block.
        let then_margin = if let ast::StmtKind::For { init, cond, next, .. } = &stmt.kind {
            let header_len = self.estimate_for_header_size(init, cond, next);
            // A wrapped header can leave clauses beside the closing parenthesis.
            if header_len >= self.space_left() {
                return Decision { outcome: false, is_cached: false };
            }
            header_len
        } else {
            let kw = if matches!(stmt.kind, ast::StmtKind::While(..)) { "while" } else { "if" };
            // `kw (cond)`.
            let header_len = kw.len() + 3 + self.estimate_size(cond);
            // The body follows a header that fits, after a space. A wider header wraps and
            // leaves the body beside `) `.
            if header_len <= self.space_left() { header_len + 1 } else { 2 }
        };
        // The source of a body can differ in width from its inlined form, so measure it as
        // printed.
        let body_len = Some(self.estimate_inline_stmt_size(then));
        if !self.is_inline_stmt(then, then_margin, body_len)
            || els_opt.is_some_and(|els| !self.is_inline_stmt(els, 6, None))
        {
            return Decision { outcome: false, is_cached: false };
        }

        // If the parent would fit, check all of its children.
        if matches!(then.kind, ast::StmtKind::If(..)) {
            let child_decision = self.is_single_line_block(then);
            if !child_decision.outcome {
                return child_decision;
            }
        }
        if let Some(stmt) = els_opt {
            if matches!(stmt.kind, ast::StmtKind::If(..)) {
                return self.is_single_line_block(stmt);
            } else if self.is_multiline_block_stmt(stmt, true) {
                return Decision { outcome: false, is_cached: false };
            }
        }

        // If all children can also fit, allow single-line block.
        Decision { outcome: true, is_cached: false }
    }

    fn is_inline_stmt(
        &self,
        stmt: &'ast ast::Stmt<'ast>,
        header_len: usize,
        body_len: Option<usize>,
    ) -> bool {
        let span = Self::inline_stmt_span(stmt);
        if matches!(
            self.config.single_line_statement_blocks,
            config::SingleLineBlockStyle::Preserve
        ) && !self.same_source_line(span.lo(), span.hi())
        {
            return false;
        }
        if header_len + body_len.unwrap_or_else(|| self.estimate_size(span)) >= self.space_left() {
            return false;
        }
        if let ast::StmtKind::If(_, _, Some(els)) = &stmt.kind {
            return self.is_inline_stmt(els, 6, None);
        }
        true
    }

    fn inline_stmt_span(stmt: &ast::Stmt<'_>) -> Span {
        if let ast::StmtKind::If(cond, then, _) = &stmt.kind {
            cond.span.to(then.span)
        } else {
            stmt.span
        }
    }

    /// Checks if a statement was explicitly written in a new line.
    fn is_stmt_in_new_line(&self, cond: Span, then: &'ast ast::Stmt<'ast>) -> bool {
        let span_between = cond.between(then.span);
        if let Some(snip) = self.snippet(span_between) {
            // Check for newlines after the closing parenthesis of the `if (...)`.
            if let Some((_, after_paren)) = snip.rsplit_once(')') {
                return after_paren.contains('\n');
            }
        }
        false
    }

    /// Returns true if eliding the braces of `then` would expose an inner `if` to a
    /// trailing `else` or change the AST shape on round-trip.
    fn then_block_can_capture_trailing_else(
        then: &'ast ast::Stmt<'ast>,
        has_outer_else: bool,
    ) -> bool {
        if has_outer_else
            && matches!(then.kind, ast::StmtKind::For { .. } | ast::StmtKind::While(..))
        {
            return true;
        }
        let ast::StmtKind::Block(block) = &then.kind else { return false };
        if block.stmts.len() != 1 {
            return false;
        }
        match &block.stmts[0].kind {
            ast::StmtKind::If(_, _, inner_else) => has_outer_else || inner_else.is_some(),
            ast::StmtKind::While(..) | ast::StmtKind::For { .. } => has_outer_else,
            _ => false,
        }
    }

    /// Checks if a block statement `{ ... }` contains more than one line of actual code.
    fn is_multiline_block_stmt(
        &mut self,
        stmt: &'ast ast::Stmt<'ast>,
        empty_as_multiline: bool,
    ) -> bool {
        match &stmt.kind {
            ast::StmtKind::Block(block) => {
                self.is_multiline_block(block, empty_as_multiline, false)
            }
            ast::StmtKind::While(..) => !self.is_single_line_block(stmt).outcome,

            // A parent's source-width estimate cannot account for normalized loop clauses.
            ast::StmtKind::For { .. } => true,

            ast::StmtKind::If(_, _, Some(_)) => true,
            ast::StmtKind::If(_, then, None) => {
                self.peek_comment_between(stmt.span.lo(), then.span.lo()).is_some()
                    || self.is_multiline_block_stmt(then, empty_as_multiline)
            }

            // these ones always has an inner block, so we mark them as multiline
            ast::StmtKind::Assembly(_)
            | ast::StmtKind::DoWhile(_, _)
            | ast::StmtKind::Try(_)
            | ast::StmtKind::UncheckedBlock(_)
            | ast::StmtKind::DeclMulti(_, _)
            | ast::StmtKind::DeclSingle(_) => true,

            ast::StmtKind::Break
            | ast::StmtKind::Continue
            | ast::StmtKind::Emit(_, _)
            | ast::StmtKind::Expr(_)
            | ast::StmtKind::Return(_)
            | ast::StmtKind::Revert(_, _)
            | ast::StmtKind::Placeholder => {
                // Internal comments can force hard breaks even when the source occupies one line.
                self.peek_comment_between(stmt.span.lo(), stmt.span.hi()).is_some()
            }
        }
    }

    /// Checks if a block statement `{ ... }` should be treated as multiline,
    /// either because it spans multiple lines or contains multiple statements.
    fn is_multiline_block(
        &mut self,
        block: &'ast ast::Block<'ast>,
        empty_as_multiline: bool,
        force_single_as_multiline: bool,
    ) -> bool {
        if block.stmts.is_empty() {
            return empty_as_multiline;
        }
        // A block with multiple statements should never be inlined, regardless of
        // whether it was written on a single line in the source.
        if block.stmts.len() > 1 {
            return true;
        }

        if force_single_as_multiline {
            return true;
        }

        // Preserve source layout unless Single requests structural inlining. Comments still
        // require the source-line check, as they can force breaks in the printed body.
        if (!matches!(
            self.config.single_line_statement_blocks,
            config::SingleLineBlockStyle::Single
        ) || self.peek_comment_between(block.span.lo(), block.span.hi()).is_some())
            && !self.same_source_line(block.span.lo(), block.span.hi())
            && let Some(snip) = self.snippet(block.span)
        {
            let mut code_lines = snip.lines().filter(|line| {
                let trimmed = line.trim();
                // Ignore empty lines and lines with only '{' or '}'.
                !trimmed.is_empty() && trimmed != "{" && trimmed != "}"
            });
            if code_lines.nth(1).is_some() {
                return true;
            }
        }

        let stmt = &block.stmts[0];
        // Removing the outer braces would leave a standalone block that still prints multiline.
        if matches!(stmt.kind, ast::StmtKind::Block(_)) {
            return true;
        }
        // Collapsing a nested body can move trailing comments outside its span. Keep the
        // enclosing braces independently of how many source lines the child occupies.
        if matches!(stmt.kind, ast::StmtKind::If(..) | ast::StmtKind::While(..))
            && self.peek_comment_between(block.span.lo(), block.span.hi()).is_some()
        {
            return true;
        }
        // Keep comment context stable when wrapping can introduce new lines after the statement.
        if self.config.wrap_comments
            && self.peek_comment_between(stmt.span.hi(), block.span.hi()).is_some()
        {
            return true;
        }

        // Comments can break single-line layout. Mark block as multiline if there is a comment at
        // the beginning.
        if self.peek_comment_between(block.span.lo(), stmt.span.lo()).is_some() {
            return true;
        }

        self.is_multiline_block_stmt(stmt, empty_as_multiline)
    }

    fn for_header_span(
        span: Span,
        init: &Option<&mut ast::Stmt<'_>>,
        cond: &Option<&mut ast::Expr<'_>>,
        next: &Option<&mut ast::Expr<'_>>,
    ) -> Span {
        span.with_hi(
            next.as_ref()
                .map(|expr| expr.span.hi())
                .or_else(|| cond.as_ref().map(|expr| expr.span.hi()))
                .or_else(|| init.as_ref().map(|stmt| stmt.span.hi()))
                .unwrap_or(span.lo()),
        )
    }

    /// Measures the printed clauses, rather than source spelling or whitespace, so normalization
    /// cannot change the inline decision on the second pass.
    fn estimate_for_header_size(
        &self,
        init: &'ast Option<&mut ast::Stmt<'ast>>,
        cond: &'ast Option<&mut ast::Expr<'ast>>,
        next: &'ast Option<&mut ast::Expr<'ast>>,
    ) -> usize {
        let mut state = self.statement_sizing_state();
        if let Some(init) = init {
            state.print_stmt_bound(init, Some(init.span.hi()));
        } else {
            state.word(";");
        }
        if let Some(cond) = cond {
            state.nbsp();
            state.print_expr(cond);
        }
        state.word(";");
        if let Some(next) = next {
            state.nbsp();
            state.print_expr(next);
        }
        // 'for (' + clauses + ') '.
        7 + state.s.eof().len()
    }

    /// Measures the normalized body without letting a parent's inline decision remove required
    /// braces. For an `if`, the `else` branch is measured separately by `is_inline_stmt`.
    fn estimate_inline_stmt_size(&self, stmt: &'ast ast::Stmt<'ast>) -> usize {
        let mut state = self.statement_sizing_state();
        state.single_line_stmt = Some(true);
        if let ast::StmtKind::If(cond, then, _) = &stmt.kind {
            state.word("if (");
            state.print_expr(cond);
            state.word(") ");
            state.print_stmt_as_block(then, then.span.hi(), true);
        } else {
            state.print_stmt_as_block(stmt, stmt.span.hi(), true);
        }
        // The sizing state has no comments. A line comment inside the braces of the body stays
        // beside the inlined statement, so add its width and the space before it.
        let comments_len = self
            .comments
            .iter()
            .skip_while(|cmnt| cmnt.pos() < stmt.span.lo())
            .take_while(|cmnt| cmnt.pos() < stmt.span.hi())
            .filter(|cmnt| !cmnt.style.is_blank())
            .map(|cmnt| 1 + cmnt.lines.iter().map(String::len).sum::<usize>())
            .sum::<usize>();
        state.s.eof().len() + comments_len
    }

    /// Keeps both the printer and explicit layout decisions unbounded while measuring statements.
    fn statement_sizing_state(&self) -> Self {
        let mut config = (*self.config).clone();
        config.line_length = SIZE_INFINITY as usize;
        let mut state = Self::new(self.file, config.into(), Default::default(), Default::default());
        // Measure indentation in spaces even when the output uses tabs.
        state.s = crate::pp::Printer::new(SIZE_INFINITY as usize, None);
        state.inline_assignments = true;
        state
    }

    fn can_header_be_inlined(&mut self, func: &ast::ItemFunction<'_>) -> bool {
        self.estimate_header_size(func) <= self.space_left()
    }

    fn can_header_params_be_inlined(&mut self, func: &ast::ItemFunction<'_>) -> bool {
        self.estimate_header_params_size(func) <= self.space_left()
    }

    fn estimate_header_size(&mut self, func: &ast::ItemFunction<'_>) -> usize {
        let ast::ItemFunction { kind: _, ref header, ref body, body_span: _ } = *func;

        // ' ' + visibility
        let visibility = header.visibility.map_or(0, |v| self.estimate_size(v.span) + 1);
        // ' ' + state mutability
        let mutability = header.state_mutability.map_or(0, |sm| self.estimate_size(sm.span) + 1);
        // ' ' + modifier + (' ' + modifier)
        let m = header.modifiers.iter().fold(0, |len, m| len + self.estimate_size(m.span()));
        let modifiers = if m != 0 { m + 1 } else { 0 };
        // ' ' + override
        let override_ = header.override_.as_ref().map_or(0, |o| self.estimate_size(o.span) + 1);
        // ' ' + virtual
        let virtual_ = if header.virtual_.is_none() { 0 } else { 8 };
        // ' returns(' + var + (', ' + var) + ')'
        let returns = header.returns.as_ref().map_or(0, |ret| {
            ret.vars
                .iter()
                .fold(0, |len, p| if len != 0 { len + 2 } else { 10 } + self.estimate_var_size(p))
        });
        // ' {' or ';'
        let end = if body.is_some() { 2 } else { 1 };

        self.estimate_header_params_size(func)
            + visibility
            + mutability
            + modifiers
            + override_
            + virtual_
            + returns
            + end
    }

    fn estimate_header_params_size(&mut self, func: &ast::ItemFunction<'_>) -> usize {
        let ast::ItemFunction { kind, ref header, body: _, body_span: _ } = *func;

        let kw = match kind {
            ast::FunctionKind::Constructor => 11, // 'constructor'
            ast::FunctionKind::Function => 9,     // 'function '
            ast::FunctionKind::Modifier => 9,     // 'modifier '
            ast::FunctionKind::Fallback => 8,     // 'fallback'
            ast::FunctionKind::Receive => 7,      // 'receive'
        };

        // '(' + param + (', ' + param) + ')'
        let params = header
            .parameters
            .vars
            .iter()
            .fold(0, |len, p| if len != 0 { len + 2 } else { 2 } + self.estimate_var_size(p));

        kw + header.name.map_or(0, |name| self.estimate_size(name.span)) + std::cmp::max(2, params)
    }

    /// Estimates a comment-free binary expression using the printed operator spacing.
    fn estimate_binary_size(&self, expr: &ast::Expr<'_>) -> usize {
        match &expr.kind {
            ast::ExprKind::Binary(lhs, op, rhs) => {
                let spaces = if self.config.pow_no_space && matches!(op.kind, ast::BinOpKind::Pow) {
                    0
                } else {
                    2
                };
                self.estimate_binary_size(lhs)
                    + op.kind.to_str().len()
                    + spaces
                    + self.estimate_binary_size(rhs)
            }
            ast::ExprKind::Tuple(exprs) if let [SpannedOption::Some(inner)] = exprs.as_ref() => {
                self.estimate_binary_size(inner) + 2
            }
            _ => self.estimate_size(expr.span),
        }
    }

    fn estimate_lhs_size(&self, expr: &ast::Expr<'_>, parent_op: &ast::BinOp) -> usize {
        match &expr.kind {
            ast::ExprKind::Binary(lhs, op, _) if op.kind.group() == parent_op.kind.group() => {
                self.estimate_lhs_size(lhs, op)
            }
            _ => self.estimate_size(expr.span),
        }
    }

    fn estimate_call_chain_size(&self, expr: &ast::Expr<'_>) -> Option<usize> {
        match &expr.kind {
            ast::ExprKind::Call(callee, args) => {
                let ast::CallArgsKind::Unnamed(args) = &args.kind else { return None };
                let mut size = self.estimate_call_chain_size(callee)? + 2;
                for arg in args.iter() {
                    size += self.estimate_call_chain_size(arg)?;
                }
                Some(size + args.len().saturating_sub(1) * 2)
            }
            ast::ExprKind::Ident(ident) => Some(ident.to_string().len()),
            ast::ExprKind::Index(expr, kind) => {
                let index_size = match kind {
                    ast::IndexKind::Index(Some(index)) => self.estimate_call_chain_size(index)?,
                    ast::IndexKind::Index(None) => 0,
                    ast::IndexKind::Range(start, end) => {
                        let start = match start {
                            Some(start) => self.estimate_call_chain_size(start)?,
                            None => 0,
                        };
                        let end = match end {
                            Some(end) => self.estimate_call_chain_size(end)?,
                            None => 0,
                        };
                        start + end + 1
                    }
                };
                Some(self.estimate_call_chain_size(expr)? + index_size + 2)
            }
            // Zero is invariant under all number underscore configurations.
            ast::ExprKind::Lit(lit, None)
                if matches!(lit.kind, ast::LitKind::Number(_)) && lit.symbol.as_str() == "0" =>
            {
                Some(1)
            }
            ast::ExprKind::Member(expr, ident) => {
                Some(self.estimate_call_chain_size(expr)? + ident.to_string().len() + 1)
            }
            ast::ExprKind::Tuple(exprs) if let [SpannedOption::Some(expr)] = exprs.as_ref() => {
                Some(self.estimate_call_chain_size(expr)? + 2)
            }
            _ => None,
        }
    }

    fn has_comments_between_elements<I>(&self, limits: Span, elements: I) -> bool
    where
        I: IntoIterator<Item = &'ast ast::Expr<'ast>>,
    {
        let mut last_span_end = limits.lo();
        for expr in elements {
            if self.has_comment_between(last_span_end, expr.span.lo()) {
                return true;
            }
            last_span_end = expr.span.hi();
        }

        self.has_comment_between(last_span_end, limits.hi())
    }
}

// -- HELPERS (language-specific) ----------------------------------------------

#[derive(Debug)]
enum MemberOrCallArgs {
    Member(usize),
    CallArgs(usize, bool),
}

impl MemberOrCallArgs {
    const fn size(&self) -> usize {
        match self {
            Self::CallArgs(size, ..) | Self::Member(size) => *size,
        }
    }

    const fn member_size(&self) -> usize {
        match self {
            Self::CallArgs(..) => 0,
            Self::Member(size) => *size,
        }
    }

    const fn has_comments(&self) -> bool {
        matches!(self, Self::CallArgs(.., true))
    }
}

#[derive(Debug, Clone)]
#[expect(dead_code)]
enum AttributeKind<'ast> {
    Visibility(ast::Visibility),
    StateMutability(ast::StateMutability),
    Virtual,
    Override(&'ast ast::Override<'ast>),
    Modifier(&'ast ast::Modifier<'ast>),
}

type AttributeCommentMap = HashMap<BytePos, (Vec<Comment>, Vec<Comment>, Vec<Comment>)>;

#[derive(Debug, Clone)]
struct AttributeInfo<'ast> {
    kind: AttributeKind<'ast>,
    span: Span,
}

/// Helper struct to map attributes to their associated comments in function headers.
struct AttributeCommentMapper<'ast> {
    limit_pos: BytePos,
    comments: Vec<Comment>,
    attributes: Vec<AttributeInfo<'ast>>,
}

impl<'ast> AttributeCommentMapper<'ast> {
    fn new(returns: Option<&'ast ast::ParameterList<'ast>>, body_pos: BytePos) -> Self {
        Self {
            comments: Vec::new(),
            attributes: Vec::new(),
            limit_pos: returns.as_ref().map_or(body_pos, |ret| ret.span.lo()),
        }
    }

    #[allow(clippy::type_complexity)]
    fn build(
        mut self,
        state: &mut State<'_, 'ast>,
        header: &'ast ast::FunctionHeader<'ast>,
    ) -> (AttributeCommentMap, Vec<AttributeInfo<'ast>>, BytePos) {
        let first_attr = self.collect_attributes(header);
        if !self.attributes.is_empty() {
            self.cache_comments(state);
        }
        (self.map(), self.attributes, first_attr)
    }

    fn map(&mut self) -> AttributeCommentMap {
        let mut map = HashMap::new();
        for a in 0..self.attributes.len() {
            let is_last = a == self.attributes.len() - 1;
            let (mut before, mut inner, mut after) = (Vec::new(), Vec::new(), Vec::new());

            let before_limit = self.attributes[a].span.lo();
            let inner_limit = self.attributes[a].span.hi();
            let after_limit =
                if is_last { self.limit_pos } else { self.attributes[a + 1].span.lo() };

            let mut c = 0;
            while c < self.comments.len() {
                if self.comments[c].pos() <= before_limit {
                    before.push(self.comments.remove(c));
                } else if self.comments[c].pos() <= inner_limit {
                    inner.push(self.comments.remove(c));
                } else if (after.is_empty() || is_last) && self.comments[c].pos() <= after_limit {
                    after.push(self.comments.remove(c));
                } else {
                    c += 1;
                }
            }
            map.insert(before_limit, (before, inner, after));
        }
        map
    }

    fn collect_attributes(&mut self, header: &'ast ast::FunctionHeader<'ast>) -> BytePos {
        let mut first_pos = BytePos(u32::MAX);
        if let Some(v) = header.visibility {
            if v.span.lo() < first_pos {
                first_pos = v.span.lo()
            }
            self.attributes
                .push(AttributeInfo { kind: AttributeKind::Visibility(*v), span: v.span });
        }
        if let Some(sm) = header.state_mutability {
            if sm.span.lo() < first_pos {
                first_pos = sm.span.lo()
            }
            self.attributes
                .push(AttributeInfo { kind: AttributeKind::StateMutability(*sm), span: sm.span });
        }
        if let Some(span) = header.virtual_ {
            if span.lo() < first_pos {
                first_pos = span.lo()
            }
            self.attributes.push(AttributeInfo { kind: AttributeKind::Virtual, span });
        }
        if let Some(ref o) = header.override_ {
            if o.span.lo() < first_pos {
                first_pos = o.span.lo()
            }
            self.attributes.push(AttributeInfo { kind: AttributeKind::Override(o), span: o.span });
        }
        for m in header.modifiers.iter() {
            if m.span().lo() < first_pos {
                first_pos = m.span().lo()
            }
            self.attributes
                .push(AttributeInfo { kind: AttributeKind::Modifier(m), span: m.span() });
        }
        self.attributes.sort_by_key(|attr| attr.span.lo());
        first_pos
    }

    fn cache_comments(&mut self, state: &mut State<'_, 'ast>) {
        let mut pending = None;
        for cmnt in state.comments.iter() {
            if cmnt.pos() >= self.limit_pos {
                break;
            }
            match pending {
                Some(ref p) => pending = Some(p + 1),
                None => pending = Some(0),
            }
        }
        while let Some(p) = pending {
            if p == 0 {
                pending = None;
            } else {
                pending = Some(p - 1);
            }
            let cmnt = state.next_comment().unwrap();
            if cmnt.style.is_blank() {
                continue;
            }
            self.comments.push(cmnt);
        }
    }
}

const fn stmt_needs_semi(stmt: &ast::StmtKind<'_>) -> bool {
    match stmt {
        ast::StmtKind::Assembly { .. }
        | ast::StmtKind::Block { .. }
        | ast::StmtKind::For { .. }
        | ast::StmtKind::If { .. }
        | ast::StmtKind::Try { .. }
        | ast::StmtKind::UncheckedBlock { .. }
        | ast::StmtKind::While { .. } => false,

        ast::StmtKind::DeclSingle { .. }
        | ast::StmtKind::DeclMulti { .. }
        | ast::StmtKind::Break { .. }
        | ast::StmtKind::Continue { .. }
        | ast::StmtKind::DoWhile { .. }
        | ast::StmtKind::Emit { .. }
        | ast::StmtKind::Expr { .. }
        | ast::StmtKind::Return { .. }
        | ast::StmtKind::Revert { .. }
        | ast::StmtKind::Placeholder { .. } => true,
    }
}

/// Returns `true` if the item needs an isolated line break.
fn item_needs_iso(item: &ast::ItemKind<'_>) -> bool {
    match item {
        ast::ItemKind::Pragma(..)
        | ast::ItemKind::Import(..)
        | ast::ItemKind::Using(..)
        | ast::ItemKind::Variable(..)
        | ast::ItemKind::Udvt(..)
        | ast::ItemKind::Enum(..)
        | ast::ItemKind::Error(..)
        | ast::ItemKind::Event(..) => false,

        ast::ItemKind::Contract(..) => true,

        ast::ItemKind::Struct(strukt) => !strukt.fields.is_empty(),
        ast::ItemKind::Function(func) => {
            func.body.as_ref().is_some_and(|b| !b.is_empty())
                && !matches!(func.kind, ast::FunctionKind::Modifier)
        }
    }
}

const fn is_binary_expr(expr_kind: &ast::ExprKind<'_>) -> bool {
    matches!(expr_kind, ast::ExprKind::Binary(..))
}

fn has_complex_successor(expr_kind: &ast::ExprKind<'_>, left: bool) -> bool {
    match expr_kind {
        ast::ExprKind::Binary(lhs, _, rhs) => {
            if left {
                has_complex_successor(&lhs.kind, left)
            } else {
                has_complex_successor(&rhs.kind, left)
            }
        }
        ast::ExprKind::Unary(_, expr) => has_complex_successor(&expr.kind, left),
        ast::ExprKind::Lit(..) | ast::ExprKind::Ident(_) => false,
        ast::ExprKind::Tuple(..) => false,
        _ => true,
    }
}

const fn is_call(expr_kind: &ast::ExprKind<'_>) -> bool {
    matches!(expr_kind, ast::ExprKind::Call(..))
}

/// Returns true if this is a call with named arguments (struct-style syntax).
/// Used to determine if `.field` after such a call should avoid breaking.
/// E.g., `_lzSend({_dstEid: x, ...}).guid` → true (named args call)
/// E.g., `someFunc(a, b).field` → false (positional args)
const fn is_call_with_named_args(expr_kind: &ast::ExprKind<'_>) -> bool {
    if let ast::ExprKind::Call(_, args) = expr_kind {
        matches!(args.kind, ast::CallArgsKind::Named(_))
    } else {
        false
    }
}

fn is_call_chain(expr_kind: &ast::ExprKind<'_>, must_have_child: bool) -> bool {
    match expr_kind {
        ast::ExprKind::Index(child, ..) | ast::ExprKind::Member(child, ..) => {
            is_call_chain(&child.kind, false)
        }
        ast::ExprKind::Tuple(exprs) if let [SpannedOption::Some(child)] = exprs.as_ref() => {
            is_call_chain(&child.kind, must_have_child)
        }
        _ => !must_have_child && is_call(expr_kind),
    }
}

fn call_chain_contains_options(expr: &ast::Expr<'_>) -> bool {
    match &expr.peel_parens().kind {
        ast::ExprKind::CallOptions(..) => true,
        ast::ExprKind::Call(expr, ..)
        | ast::ExprKind::Index(expr, ..)
        | ast::ExprKind::Member(expr, ..) => call_chain_contains_options(expr),
        _ => false,
    }
}

fn is_call_with_opts_and_args(expr_kind: &ast::ExprKind<'_>) -> bool {
    if let ast::ExprKind::Call(call_expr, call_args) = expr_kind {
        matches!(call_expr.kind, ast::ExprKind::CallOptions(..)) && !call_args.is_empty()
    } else {
        false
    }
}

#[derive(Debug)]
struct Decision {
    outcome: bool,
    is_cached: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinOpGroup {
    Arithmetic,
    Bitwise,
    Comparison,
    Logical,
}

trait BinOpExt {
    fn group(&self) -> BinOpGroup;
}

impl BinOpExt for ast::BinOpKind {
    fn group(&self) -> BinOpGroup {
        match self {
            Self::Or | Self::And => BinOpGroup::Logical,
            Self::Eq | Self::Ne | Self::Lt | Self::Le | Self::Gt | Self::Ge => {
                BinOpGroup::Comparison
            }
            Self::BitOr | Self::BitXor | Self::BitAnd | Self::Shl | Self::Shr | Self::Sar => {
                BinOpGroup::Bitwise
            }
            Self::Add | Self::Sub | Self::Mul | Self::Div | Self::Rem | Self::Pow => {
                BinOpGroup::Arithmetic
            }
        }
    }
}

/// Calculates the size the callee's "head," excluding its arguments.
///
/// # Examples
///
/// - `myFunction(..)`: 8 (length of `myFunction`)
/// - `uint256(..)`: 7 (length of `uint256`)
/// - `abi.encode(..)`: 10 (length of `abi.encode`)
/// - `foo(..).bar(..)`: 3 (length of `foo`)
pub(super) fn get_callee_head_size(callee: &ast::Expr<'_>) -> usize {
    match &callee.kind {
        ast::ExprKind::Ident(id) => id.as_str().len(),
        ast::ExprKind::Type(ast::Type { kind: ast::TypeKind::Elementary(ty), .. }) => {
            ty.to_abi_str().len()
        }
        ast::ExprKind::Index(base, idx) => {
            let idx_len = match idx {
                ast::IndexKind::Index(expr) => expr.as_ref().map_or(0, |e| get_callee_head_size(e)),
                ast::IndexKind::Range(e1, e2) => {
                    1 + e1.as_ref().map_or(0, |e| get_callee_head_size(e))
                        + e2.as_ref().map_or(0, |e| get_callee_head_size(e))
                }
            };
            get_callee_head_size(base) + 2 + idx_len
        }
        ast::ExprKind::Member(base, member_ident) => {
            match &base.kind {
                ast::ExprKind::Ident(..) | ast::ExprKind::Type(..) => {
                    get_callee_head_size(base) + 1 + member_ident.as_str().len()
                }

                // Chainned calls are not traversed, and instead just the member identifier is used
                ast::ExprKind::Member(child, ..) if !is_call(&child.kind) => {
                    get_callee_head_size(base) + 1 + member_ident.as_str().len()
                }
                _ => member_ident.as_str().len(),
            }
        }
        ast::ExprKind::Binary(lhs, _, _) => get_callee_head_size(lhs),

        // If the callee is not an identifier or member access, it has no "head"
        _ => 0,
    }
}

/// Counts member links in an assignment RHS, through calls and indexes.
fn assignment_member_depth(expr: &ast::Expr<'_>) -> usize {
    match &expr.kind {
        ast::ExprKind::Member(child, _) => 1 + assignment_member_depth(child),
        ast::ExprKind::Call(child, _) | ast::ExprKind::Index(child, _) => {
            assignment_member_depth(child)
        }
        _ => 0,
    }
}

/// Returns whether `ty` is a mapping or an array of mappings.
fn is_mapping_ty(ty: &ast::Type<'_>) -> bool {
    match &ty.kind {
        ast::TypeKind::Mapping(..) => true,
        ast::TypeKind::Array(array) => is_mapping_ty(&array.element),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FormatterConfig, InlineConfig};
    use foundry_common::comments::Comments;
    use solar::{
        interface::{Session, source_map::FileName},
        sema::Compiler,
    };
    use std::sync::Arc;

    /// This helper extracts function headers from the AST and passes them to the test function.
    fn parse_and_test<F>(source: &str, test_fn: F)
    where
        F: FnOnce(&mut State<'_, '_>, &ast::ItemFunction<'_>) + Send,
    {
        let session = Session::builder().with_buffer_emitter(Default::default()).build();
        let mut compiler = Compiler::new(session);

        compiler
            .enter_mut(|c| -> solar::interface::Result<()> {
                let mut pcx = c.parse();
                pcx.set_resolve_imports(false);

                // Create a source file using stdin as the filename
                let file = c
                    .sess()
                    .source_map()
                    .new_source_file(FileName::Stdin, source)
                    .map_err(|e| c.sess().dcx.err(e.to_string()).emit())?;

                pcx.add_file(file.clone());
                pcx.parse();
                c.dcx().has_errors()?;

                // Get AST from parsed source and setup the formatter
                let gcx = c.gcx();
                let (_, source_obj) = gcx.get_ast_source(&file.name).expect("Failed to get AST");
                let ast = source_obj.ast.as_ref().expect("No AST found");
                let comments =
                    Comments::new(&source_obj.file, gcx.sess.source_map(), true, false, None);
                let config = Arc::new(FormatterConfig::default());
                let inline_config = InlineConfig::default();
                let mut state = State::new(&source_obj.file, config, inline_config, comments);

                // Extract the first function header (either top-level or inside a contract)
                let func = ast
                    .items
                    .iter()
                    .find_map(|item| match &item.kind {
                        ast::ItemKind::Function(func) => Some(func),
                        ast::ItemKind::Contract(contract) => {
                            contract.body.iter().find_map(|contract_item| {
                                match &contract_item.kind {
                                    ast::ItemKind::Function(func) => Some(func),
                                    _ => None,
                                }
                            })
                        }
                        _ => None,
                    })
                    .expect("No function found in source");

                // Run the closure
                test_fn(&mut state, func);

                Ok(())
            })
            .expect("Test failed");
    }

    #[test]
    fn test_estimate_header_sizes() {
        let test_cases = [
            ("function foo();", 14, 15),
            ("function foo() {}", 14, 16),
            ("function foo() public {}", 14, 23),
            ("function foo(uint256 a) public {}", 23, 32),
            ("function foo(uint256 a, address b, bool c) public {}", 42, 51),
            ("function foo() public pure {}", 14, 28),
            ("function foo() public virtual {}", 14, 31),
            ("function foo() public override {}", 14, 32),
            ("function foo() public onlyOwner {}", 14, 33),
            ("function foo() public returns(uint256) {}", 14, 40),
            ("function foo() public returns(uint256, address) {}", 14, 49),
            ("function foo(uint256 a) public virtual override returns(uint256) {}", 23, 66),
            ("function foo() external payable {}", 14, 33),
            // other function types
            ("contract C { constructor() {} }", 13, 15),
            ("contract C { constructor(uint256 a) {} }", 22, 24),
            ("contract C { modifier onlyOwner() {} }", 20, 22),
            ("contract C { modifier onlyRole(bytes32 role) {} }", 31, 33),
            ("contract C { fallback() external payable {} }", 10, 29),
            ("contract C { receive() external payable {} }", 9, 28),
        ];

        for (source, expected_params, expected_header) in &test_cases {
            parse_and_test(source, |state, func| {
                let params_size = state.estimate_header_params_size(func);
                assert_eq!(
                    params_size, *expected_params,
                    "Failed params size: expected {expected_params}, got {params_size} for source: {source}",
                );

                let header_size = state.estimate_header_size(func);
                assert_eq!(
                    header_size, *expected_header,
                    "Failed header size: expected {expected_header}, got {header_size} for source: {source}",
                );
            });
        }
    }
}
