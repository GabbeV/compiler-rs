//! HTML element printing, attributes, and element utilities.
//!
//! Contains `impl AstroCodegen` methods for rendering plain HTML elements
//! (non-component), including attribute handling, `set:html`/`set:text`
//! directives on HTML elements, `<slot>` element rendering, transition
//! attributes, and element classification helpers (`is_void_element`,
//! `is_head_element`).

use super::AstroCodegen;
use super::escape::{escape_html_attribute, escape_template_literal};
use super::runtime;
use super::whitespace::{has_is_raw_attr, is_raw_element_name};
use crate::css_scoping;
use crate::options::ScopedStyleStrategy;
use crate::scanner::{
    get_jsx_attribute_name, is_equal_jsx_attribute_name, jsx_attribute_value_is_empty,
};
use oxc_allocator::{CloneIn, TakeIn};
use oxc_ast::ast::*;
use oxc_span::{GetSpan, SPAN, Span};
use oxc_syntax::operator::BinaryOperator;

/// Scope identifier for an element — either a CSS class or a data attribute,
/// depending on the `scopedStyleStrategy`.
#[derive(Clone)]
pub(super) enum ScopeId {
    /// `where` or `class` strategy: inject `class="astro-{hash}"`.
    Class(String),
    /// `attribute` strategy: inject `data-astro-cid-{hash}` as a boolean attribute.
    DataAttribute(String),
}

impl ScopeId {
    /// The value to embed in class lists / spread attributes (e.g. `"astro-{hash}"`).
    pub(super) fn class_value(&self) -> String {
        match self {
            ScopeId::Class(v) => v.clone(),
            ScopeId::DataAttribute(v) => format!("astro-{v}"),
        }
    }

    /// The attribute name for the `attribute` strategy (e.g. `"data-astro-cid-{hash}`) as a boolean attribute.
    pub(super) fn data_attr_name(&self) -> String {
        match self {
            ScopeId::DataAttribute(v) => format!("data-astro-cid-{v}"),
            ScopeId::Class(_) => unreachable!("data_attr_name called on Class variant"),
        }
    }

    pub(super) fn is_attribute_strategy(&self) -> bool {
        matches!(self, ScopeId::DataAttribute(_))
    }
}

/// Returns `true` for HTML void elements that must not have a closing tag.
pub(super) fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "selectedcontent" // HTML customizable select element
            | "source"
            | "track"
            | "wbr"
    )
}

/// Elements that can appear in `<head>` and should NOT trigger `$$maybeRenderHead`.
pub(super) fn is_head_element(name: &str) -> bool {
    matches!(
        name,
        "html"
            | "head"
            | "base"
            | "basefont"
            | "bgsound"
            | "link"
            | "meta"
            | "noframes"
            | "script"
            | "style"
            | "template"
            | "title"
    )
}

/// Convert a byte offset to a 1-based line number and 1-based UTF-16 column.
pub(super) fn source_location(source_text: &str, byte_offset: u32) -> (u32, u32) {
    let offset = (byte_offset as usize).min(source_text.len());
    let bytes = source_text.as_bytes();
    let mut line = 1u32;
    let mut line_start = 0usize;
    let mut index = 0usize;

    while index < offset {
        match bytes[index] {
            b'\r' => {
                line += 1;
                if bytes.get(index + 1) == Some(&b'\n') && index + 1 < offset {
                    index += 1;
                }
                line_start = index + 1;
            }
            b'\n' => {
                line += 1;
                line_start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }

    let column = source_text[line_start..offset].encode_utf16().count() as u32 + 1;
    (line, column)
}

/// Use the first child's source position, or the opening tag's name position when there are no children.
/// Element and comment child locations start just inside their opening delimiters.
pub(super) fn source_location_for_element(
    source_text: &str,
    element: &JSXElement<'_>,
) -> (u32, u32) {
    let byte_offset = match element.children.first() {
        Some(JSXChild::Text(text)) => text.span.start,
        Some(JSXChild::Element(child)) => child.span.start + 1,
        Some(JSXChild::AstroComment(comment)) => comment.span.start + 4,
        Some(child) => child.span().start,
        None => element.opening_element.span.start + 1,
    };
    source_location(source_text, byte_offset)
}

impl<'a> AstroCodegen<'a> {
    pub(super) fn scope_id_for(&self, name: &str) -> Option<ScopeId> {
        if self.has_scoped_styles && css_scoping::should_scope_element(name) {
            let hash = &self.source_hash;
            match self.options.scoped_style_strategy() {
                ScopedStyleStrategy::Attribute => Some(ScopeId::DataAttribute(hash.clone())),
                _ => Some(ScopeId::Class(format!("astro-{hash}"))),
            }
        } else {
            None
        }
    }

    fn print_source_annotation(&mut self, name: &str, element: &JSXElement<'a>) {
        if !self.options.annotate_source_file
            || name == "html"
            || !css_scoping::should_scope_element(name)
        {
            return;
        }

        let Some(filename) = self.options.filename.clone() else {
            return;
        };
        let filename = escape_html_attribute(&filename).into_owned();
        let (line, column) = source_location_for_element(self.source_text, element);
        let location = format!("{line}:{column}");
        self.print_parts([
            " data-astro-source-file=\"",
            &filename,
            "\" data-astro-source-loc=\"",
            &location,
            "\"",
        ]);
    }

    /// Print an HTML (non-component) element.
    pub(super) fn print_html_element(&mut self, el: &mut JSXElement<'a>, name: &str) {
        // Handle <slot> element specially — it's a slot placeholder, not an HTML element.
        // Unless it has `is:inline`, in which case render as raw HTML.
        if name == "slot" && !Self::has_is_inline_attribute(&el.opening_element.attributes) {
            self.print_slot_element(el);
            return;
        }

        let is_head = name == "head";
        let is_template = name == "template";
        let was_in_head = self.in_head;

        // Track non-hoistable context for nested style elements
        let is_non_hoistable = matches!(name, "svg" | "noscript" | "template");
        let was_in_non_hoistable = self.in_non_hoistable;
        if is_non_hoistable {
            self.in_non_hoistable = true;
        }

        if is_head {
            self.in_head = true;
            self.has_explicit_head = true;
        }

        // Raw elements are those whose text content must never be modified:
        // <pre>, <textarea>, <script>, <style>, etc., and any element with `is:raw`.
        let is_raw = is_raw_element_name(name) || has_is_raw_attr(&el.opening_element.attributes);
        if is_raw {
            self.raw_element_depth += 1;
        }

        // Insert $$maybeRenderHead before the first body HTML element
        self.maybe_insert_render_head(name);

        // Determine if this element should receive a scope identifier
        let scope_id = self.scope_id_for(name);

        self.print("<");
        self.print(name);

        // Determine if this element should receive $$definedVars style injection
        let inject_define_vars = self.should_inject_define_vars(name);

        // Attributes (excluding set:html and set:text), with scope injection
        self.print_html_attributes(
            &mut el.opening_element,
            scope_id.as_ref(),
            inject_define_vars,
        );
        self.print_source_annotation(name, el);

        self.print(">");

        // Emit template depth tracking for HTML <template> elements
        if is_template {
            self.interpolate(self.js.call_at(
                el.opening_element.name.span(),
                runtime::TEMPLATE_ENTER,
                [self.js.id(runtime::RESULT)],
            ));
        }

        if is_head {
            self.print_jsx_children_compact(&mut el.children);
            self.interpolate(self.js.call_at(
                el.opening_element.name.span(),
                runtime::RENDER_HEAD,
                [self.js.id(runtime::RESULT)],
            ));
            // Mark that head rendering is done — prevents $$maybeRenderHead from being inserted later.
            self.render_head_inserted = true;
        } else if let Some(attr) = Self::set_directive(&el.opening_element.attributes) {
            self.print_set_directive(attr, false);
        } else if name == "script"
            && el
                .children
                .iter()
                .any(|c| matches!(c, JSXChild::AstroScript(_)))
        {
            // The script content was parsed as JS by oxc (AstroScript child).
            // For non-hoisted scripts (e.g. is:inline), emit the raw source text
            // verbatim. The content lies between the opening tag end and closing
            // tag start in the original source.
            let content_start = el.opening_element.span.end as usize;
            let content_end = el
                .closing_element
                .as_ref()
                .map(|c| c.span.start as usize)
                .unwrap_or(content_start);
            if content_start < content_end {
                let raw = &self.source_text[content_start..content_end];
                self.print(&escape_template_literal(raw));
            }
        } else {
            self.print_jsx_children_compact(&mut el.children);
        }

        if is_template {
            self.interpolate(self.js.call_at(
                el.opening_element.name.span(),
                runtime::TEMPLATE_EXIT,
                [self.js.id(runtime::RESULT)],
            ));
        }

        if !is_void_element(name) {
            self.print("</");
            self.print(name);
            self.print(">");
        }

        if is_raw {
            self.raw_element_depth -= 1;
        }
        if is_head {
            self.in_head = was_in_head;
        }
        if is_non_hoistable {
            self.in_non_hoistable = was_in_non_hoistable;
        }
    }

    /// Print a `<slot>` element as a `$$renderSlot` call.
    ///
    /// - `<slot />` → `$$renderSlot($$result, $$slots["default"])`
    /// - `<slot name="foo" />` → `$$renderSlot($$result, $$slots["foo"])`
    /// - `<slot><p>fallback</p></slot>` → `$$renderSlot($$result, $$slots["default"], $$render\`<p>fallback</p>\`)`
    fn print_slot_element(&mut self, el: &mut JSXElement<'a>) {
        let js = self.js;
        let mut key = js.string("default");
        for attr in &el.opening_element.attributes {
            if let JSXAttributeItem::Attribute(attr) = attr
                && is_equal_jsx_attribute_name(&attr.name, "name")
                && attr.value.is_some()
            {
                key = match &attr.value {
                    Some(JSXAttributeValue::StringLiteral(lit)) => {
                        self.component_string(lit.span, lit.value.as_str())
                    }
                    Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                        let name = self.jsx_value(&expr.expression);
                        let name = js.0.expression_binary(
                            SPAN,
                            js.string(""),
                            BinaryOperator::Addition,
                            name,
                        );
                        js.0.expression_binary(SPAN, name, BinaryOperator::Addition, js.string(""))
                    }
                    _ => self.attr_value(attr),
                };
                break;
            }
        }
        let slot =
            js.0.member_expression_computed(SPAN, js.id("$$slots"), key, false);
        let mut args = vec![js.id(runtime::RESULT), slot.into()];
        if !el.children.is_empty() {
            args.push(self.render(|s| s.print_jsx_children_compact(&mut el.children)));
        }
        self.interpolate(js.call_at(el.opening_element.name.span(), runtime::RENDER_SLOT, args));
    }
    /// Check if an element has the `is:inline` attribute.
    pub(super) fn has_is_inline_attribute(attrs: &[JSXAttributeItem<'a>]) -> bool {
        for attr in attrs {
            if let JSXAttributeItem::Attribute(attr) = attr
                && is_equal_jsx_attribute_name(&attr.name, "is:inline")
            {
                return true;
            }
        }
        false
    }

    pub(super) fn set_directive<'b>(
        attrs: &'b [JSXAttributeItem<'a>],
    ) -> Option<&'b JSXAttribute<'a>> {
        attrs.iter().find_map(|attr| match attr {
            JSXAttributeItem::Attribute(attr)
                if is_equal_jsx_attribute_name(&attr.name, "set:html")
                    || is_equal_jsx_attribute_name(&attr.name, "set:text") =>
            {
                Some(attr.as_ref())
            }
            _ => None,
        })
    }

    pub(super) fn print_set_directive(&mut self, attr: &JSXAttribute<'a>, component: bool) {
        let html = is_equal_jsx_attribute_name(&attr.name, "set:html");
        let value = match &attr.value {
            Some(JSXAttributeValue::StringLiteral(lit)) if !html => {
                self.print(&escape_template_literal(lit.value.as_str()));
                return;
            }
            Some(JSXAttributeValue::StringLiteral(lit)) if component => self
                .js
                .string(&super::escape::decode_html_entities(lit.value.as_str())),
            Some(
                JSXAttributeValue::StringLiteral(_) | JSXAttributeValue::ExpressionContainer(_),
            ) => self.attr_value(attr),
            _ => {
                self.interpolate(self.js.0.void_0(SPAN));
                return;
            }
        };
        self.interpolate(if html {
            self.js
                .call_at(attr.name.span(), runtime::UNESCAPE_HTML, [value])
        } else {
            value
        });
    }

    /// Returns `true` if this element should receive `$$definedVars` style injection.
    fn should_inject_define_vars(&self, name: &str) -> bool {
        !self.define_vars_values.is_empty() && css_scoping::should_scope_element(name)
    }

    /// Print all HTML attributes for an element, handling transition directives,
    /// `class`/`class:list` merging, spread attributes, and optional scope injection.
    ///
    /// `scope_id` contains the scope identifier when the element should be scoped.
    pub(super) fn print_html_attributes(
        &mut self,
        opening: &mut JSXOpeningElement<'a>,
        scope_id: Option<&ScopeId>,
        inject_define_vars: bool,
    ) {
        let attrs = &mut opening.attributes;
        let js = self.js;
        let mut static_class: Option<&str> = None;
        let mut has_class_list = false;

        let mut transition_name = None;
        let mut transition_animate = None;
        let mut transition_persist = None;

        for attr in attrs.iter() {
            if let JSXAttributeItem::Attribute(attr) = attr {
                let name = get_jsx_attribute_name(&attr.name);
                if name == "class" {
                    if let Some(JSXAttributeValue::StringLiteral(lit)) = &attr.value {
                        static_class = Some(lit.value.as_str());
                    }
                } else if name == "class:list" {
                    has_class_list =
                        matches!(attr.value, Some(JSXAttributeValue::ExpressionContainer(_)));
                } else if name == "transition:name" {
                    transition_name = Some(attr.as_ref());
                } else if name == "transition:animate" {
                    transition_animate = Some(attr.as_ref());
                } else if name == "transition:persist" {
                    transition_persist = Some(attr);
                }
            }
        }

        let has_merged_class = static_class.is_some() && has_class_list;

        // Persist ID priority: explicit persist value, else transition:name value, else a generated hash.
        if let Some(persist_attr) = transition_persist {
            if !jsx_attribute_value_is_empty(persist_attr) {
                self.print_html_attribute_with_name(
                    &mut persist_attr.clone_in(self.allocator),
                    "data-astro-transition-persist",
                );
            } else if let Some(name_attr) = transition_name {
                self.print_html_attribute_with_name(
                    &mut name_attr.clone_in(self.allocator),
                    "data-astro-transition-persist",
                );
            } else {
                let hash = self.generate_transition_hash();

                self.dynamic_attribute(
                    persist_attr.name.span(),
                    "data-astro-transition-persist",
                    js.call_at(
                        persist_attr.name.span(),
                        runtime::CREATE_TRANSITION_SCOPE,
                        [js.id(runtime::RESULT), js.string(&hash)],
                    ),
                );
            }
        }

        if let Some(attr) = transition_name.or(transition_animate) {
            let span = attr.name.span();
            let value = self.transition(span, transition_name, transition_animate);
            self.dynamic_attribute(span, "data-astro-transition-scope", value);
        }

        let mut scope_injected = false;
        let mut has_class_attr = false;
        let mut define_vars_style_injected = false;

        for attr in attrs.iter() {
            if let JSXAttributeItem::Attribute(attr) = attr
                && (is_equal_jsx_attribute_name(&attr.name, "class")
                    || is_equal_jsx_attribute_name(&attr.name, "class:list"))
            {
                has_class_attr = true;
                break;
            }
        }

        for attr in attrs {
            match attr {
                JSXAttributeItem::Attribute(attr) => {
                    let name = get_jsx_attribute_name(&attr.name);
                    // Skip set:html and set:text — handled separately
                    if name == "set:html" || name == "set:text" {
                        continue;
                    }
                    // Skip define:vars — Astro directive, not an HTML attribute
                    if name == "define:vars" {
                        continue;
                    }
                    // Skip is:global — Astro directive, not an HTML attribute
                    if name == "is:global" {
                        continue;
                    }
                    // Skip slot attribute if we're inside a conditional slot context
                    if self.skip_slot_attribute && name == "slot" {
                        continue;
                    }
                    // Skip is:inline and is:raw — Astro directives, not HTML attributes
                    if name == "is:inline" || name == "is:raw" {
                        continue;
                    }
                    // Skip transition directives — already handled above.
                    // Exception: transition:persist-props is a simple rename, handled below.
                    if name.starts_with("transition:") && name != "transition:persist-props" {
                        continue;
                    }
                    // Skip individual class if we're merging with class:list
                    if has_merged_class && name == "class" {
                        continue;
                    }
                    if name == "style" && inject_define_vars {
                        let value = self.define_vars_style_value(attr);
                        self.dynamic_attribute(attr.name.span(), "style", value);
                        define_vars_style_injected = true;
                        continue;
                    }
                    if has_merged_class && name == "class:list" {
                        if let (
                            Some(static_val),
                            Some(JSXAttributeValue::ExpressionContainer(expr)),
                        ) = (static_class, &mut attr.value)
                        {
                            let class = if let Some(sid) = scope_id
                                && !sid.is_attribute_strategy()
                            {
                                scope_injected = true;
                                js.string(&format!("{static_val} {}", sid.class_value()))
                            } else {
                                js.string(static_val)
                            };
                            let value = self.take_jsx_value(&mut expr.expression);
                            self.dynamic_attribute(
                                attr.name.span(),
                                "class:list",
                                js.array([class, value]),
                            );
                        }
                        continue;
                    }
                    if let Some(sid) = scope_id
                        && !sid.is_attribute_strategy()
                        && name == "class"
                    {
                        self.print_html_attribute_with_scope(attr, &sid.class_value());
                        scope_injected = true;
                        continue;
                    }
                    if let Some(sid) = scope_id
                        && !sid.is_attribute_strategy()
                        && name == "class:list"
                    {
                        self.print_class_list_with_scope(attr, &sid.class_value());
                        scope_injected = true;
                        continue;
                    }
                    // transition:persist-props → data-astro-transition-persist-props
                    // Simple key rename, like the Go compiler does.
                    if name == "transition:persist-props" {
                        self.print_html_attribute_with_name(
                            attr,
                            "data-astro-transition-persist-props",
                        );
                        continue;
                    }
                    self.print_html_attribute(attr);
                }
                JSXAttributeItem::SpreadAttribute(spread) => {
                    // Oxc stores the callee span as a name. Map only the opening brace.
                    let span = Span::sized(spread.span.start, 1);
                    let value = self.lower_expression(spread.argument.take_in(self.allocator), &[]);
                    let spread = if let Some(sid) = scope_id
                        && !has_class_attr
                        && !scope_injected
                        && !sid.is_attribute_strategy()
                    {
                        scope_injected = true;
                        let props =
                            js.object([js.prop(SPAN, "class", js.string(&sid.class_value()))]);
                        js.call_at(
                            span,
                            runtime::SPREAD_ATTRIBUTES,
                            [value, js.id("undefined"), props],
                        )
                    } else {
                        js.call_at(span, runtime::SPREAD_ATTRIBUTES, [value])
                    };
                    self.interpolate(spread);
                }
            }
        }

        if inject_define_vars && !define_vars_style_injected {
            self.dynamic_attribute(opening.name.span(), "style", js.id("$$definedVars"));
        }

        if let Some(sid) = scope_id
            && !scope_injected
        {
            if sid.is_attribute_strategy() {
                let attr_name = sid.data_attr_name();
                self.print_parts([" ", &attr_name]);
            } else {
                let class_val = sid.class_value();
                self.print_parts([" class=\"", &class_val, "\""]);
            }
        }
    }

    fn dynamic_attribute(&mut self, span: Span, name: &str, value: Expression<'a>) {
        self.interpolate(self.js.call_at(
            span,
            runtime::ADD_ATTRIBUTE,
            [value, self.js.string(name)],
        ));
    }

    pub(super) fn has_directive_value(attr: &JSXAttribute<'_>) -> bool {
        match &attr.value {
            Some(JSXAttributeValue::StringLiteral(_)) => true,
            Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                expr.expression.as_expression().is_some()
            }
            _ => false,
        }
    }

    pub(super) fn transition_value(&mut self, attr: Option<&JSXAttribute<'a>>) -> Expression<'a> {
        match attr {
            Some(attr) if Self::has_directive_value(attr) => self.attr_value(attr),
            _ => self.js.string(""),
        }
    }

    pub(super) fn transition(
        &mut self,
        span: Span,
        name: Option<&JSXAttribute<'a>>,
        animate: Option<&JSXAttribute<'a>>,
    ) -> Expression<'a> {
        let js = self.js;
        let name = self.transition_value(name);
        let animate = self.transition_value(animate);
        let hash = self.generate_transition_hash();
        js.call_at(
            span,
            runtime::RENDER_TRANSITION,
            [js.id(runtime::RESULT), js.string(&hash), animate, name],
        )
    }
    /// Generate a hash for transition scope.
    pub(super) fn generate_transition_hash(&mut self) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let counter = self.transition_counter;
        self.transition_counter += 1;

        // Hash the combination of source hash + counter (like Go's "%s-%v" format)
        let mut hasher = DefaultHasher::new();
        format!("{}-{}", self.source_hash, counter).hash(&mut hasher);
        let hash = hasher.finish();

        Self::to_base32_like(hash)
    }

    /// Print a class attribute with scope class appended.
    fn print_html_attribute_with_scope(&mut self, attr: &mut JSXAttribute<'a>, scope_class: &str) {
        match &mut attr.value {
            None => {
                self.print_parts([" class=\"", scope_class, "\""]);
            }
            Some(JSXAttributeValue::StringLiteral(lit)) => {
                let val = lit.value.as_str();
                if val.is_empty() {
                    self.print_parts([" class=\"", scope_class, "\""]);
                } else {
                    let escaped = escape_html_attribute(val);
                    self.print_parts([" class=\"", &escaped, " ", scope_class, "\""]);
                }
            }
            Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                let value = self.take_jsx_value(&mut expr.expression);
                self.dynamic_attribute(
                    attr.name.span(),
                    "class",
                    self.js.scoped_class(value, scope_class),
                );
            }
            _ => {
                self.print_parts([" class=\"", scope_class, "\""]);
            }
        }
    }

    /// Print a class:list attribute with scope class appended.
    fn print_class_list_with_scope(&mut self, attr: &mut JSXAttribute<'a>, scope_class: &str) {
        match &mut attr.value {
            Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                let value = self.take_jsx_value(&mut expr.expression);
                self.dynamic_attribute(
                    attr.name.span(),
                    "class:list",
                    self.js.array([value, self.js.string(scope_class)]),
                );
            }
            _ => {
                self.print_parts([" class=\"", scope_class, "\""]);
            }
        }
    }

    /// Print a single HTML attribute (static or dynamic).
    fn print_html_attribute(&mut self, attr: &mut JSXAttribute<'a>) {
        let name = get_jsx_attribute_name(&attr.name);
        self.print_html_attribute_with_name(attr, &name);
    }

    /// Print a single HTML attribute using the given output name (for key renames).
    fn print_html_attribute_with_name(&mut self, attr: &mut JSXAttribute<'a>, name: &str) {
        let escaped_name = escape_template_literal(name);
        match &mut attr.value {
            None => {
                self.print(" ");
                self.print(&escaped_name);
            }
            Some(value) => match value {
                JSXAttributeValue::StringLiteral(lit) => {
                    self.print(" ");
                    self.print(&escaped_name);
                    self.print("=\"");
                    self.print(&escape_html_attribute(lit.value.as_str()));
                    self.print("\"");
                }
                JSXAttributeValue::ExpressionContainer(expr) => {
                    let value = self.take_jsx_value(&mut expr.expression);
                    // Expression shorthand uses the entire expression as the attribute name.
                    let span = if expr.span == attr.name.span() {
                        Span::sized(attr.span.start, 1)
                    } else {
                        attr.name.span()
                    };
                    self.dynamic_attribute(span, name, value);
                }
                JSXAttributeValue::Element(el) => {
                    self.print(" ");
                    self.print(&escaped_name);
                    self.print("=\"");
                    self.print_jsx_element(el);
                    self.print("\"");
                }
                JSXAttributeValue::Fragment(frag) => {
                    self.print(" ");
                    self.print(&escaped_name);
                    self.print("=\"");
                    self.print_jsx_fragment(frag);
                    self.print("\"");
                }
            },
        }
    }
}
