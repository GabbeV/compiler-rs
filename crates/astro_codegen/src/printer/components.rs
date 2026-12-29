//! Component element printing and hydration handling.
//!
//! Contains `impl AstroCodegen` methods for rendering Astro/framework components
//! via `$$renderComponent`, including hydration directives (`client:load`,
//! `client:visible`, `client:only`, etc.) and `set:html`/`set:text` on components.

use super::AstroCodegen;
use super::elements::{ScopeId, source_location};
use super::runtime;
use super::whitespace::has_is_raw_attr;
use crate::scanner::{
    get_jsx_attribute_name, is_custom_element, is_equal_jsx_attribute_name,
    jsx_attribute_value_is_empty,
};
use oxc_allocator::TakeIn;
use oxc_ast::ast::*;
use oxc_span::{GetSpan, SPAN, Span};

pub(super) struct ComponentAttributeOptions<'a> {
    is_custom: bool,
    source_annotation: Option<(&'a str, &'a str)>,
}

/// A client hydration directive parsed from a component's attributes.
pub(super) enum HydrationDirective {
    /// `client:only="framework"` — component is not rendered server-side.
    ClientOnly,
    /// Any other `client:*` directive (e.g. `load`, `idle`, `visible`, `media`).
    Other(String),
}

impl HydrationDirective {
    /// The directive name as it appears after `client:` (e.g. `"only"`, `"load"`).
    pub fn name(&self) -> &str {
        match self {
            Self::ClientOnly => "only",
            Self::Other(name) => name,
        }
    }

    pub fn is_client_only(&self) -> bool {
        matches!(self, Self::ClientOnly)
    }
}

/// Information about component hydration directives.
pub(super) struct HydrationInfo {
    /// The parsed hydration directive.
    pub directive: HydrationDirective,
    pub span: Span,
    /// Component import path (for hydration).
    pub component_path: Option<String>,
    /// Component export name (for hydration).
    pub component_export: Option<String>,
}

/// Information about a `server:defer` directive on a component.
pub(super) struct ServerDeferInfo {
    /// Resolved component import path.
    pub component_path: Option<String>,
    /// Resolved component export name.
    pub component_export: Option<String>,
}

impl<'a> AstroCodegen<'a> {
    /// Check whether a component has a `server:defer` directive.
    pub(super) fn has_server_defer(attrs: &[JSXAttributeItem<'a>]) -> bool {
        attrs.iter().any(|attr| {
            if let JSXAttributeItem::Attribute(attr) = attr {
                is_equal_jsx_attribute_name(&attr.name, "server:defer")
            } else {
                false
            }
        })
    }

    /// Extract hydration info from a component's attributes.
    ///
    /// Returns `None` if the component has no `client:*` directive.
    pub(super) fn extract_hydration_info(attrs: &[JSXAttributeItem<'a>]) -> Option<HydrationInfo> {
        let mut info = None;

        for attr in attrs {
            if let JSXAttributeItem::Attribute(attr) = attr {
                let name = get_jsx_attribute_name(&attr.name);

                if let Some(d) = name.strip_prefix("client:") {
                    info = Some(HydrationInfo {
                        directive: if d == "only" {
                            HydrationDirective::ClientOnly
                        } else {
                            HydrationDirective::Other(d.to_string())
                        },
                        span: attr.name.span(),
                        component_path: None,
                        component_export: None,
                    });
                }
            }
        }

        info
    }

    /// Print a component element via `$$renderComponent`.
    pub(super) fn print_component_element(&mut self, el: &mut JSXElement<'a>, name: &str) {
        // Check for client:* directives
        let mut hydration_info = Self::extract_hydration_info(&el.opening_element.attributes);

        // Check if this is a custom element (has dash in name)
        let is_custom = is_custom_element(name);

        // A component with `is:raw` has its slot children treated as raw text.
        let is_raw = has_is_raw_attr(&el.opening_element.attributes);
        if is_raw {
            self.raw_element_depth += 1;
        }

        // Check for server:defer directive
        let mut server_defer_info = if Self::has_server_defer(&el.opening_element.attributes) {
            Some(ServerDeferInfo {
                component_path: None,
                component_export: None,
            })
        } else {
            None
        };

        // Resolve component path and export for client:* hydrated components
        // This info is used for client:component-path and client:component-export attributes
        if let Some(info) = &mut hydration_info {
            // Handle member expressions like "components.A" or "defaultImport.Counter1"
            if let Some((namespace, property)) = name.split_once('.') {
                if let Some(import_info) = self.component_imports.get(namespace) {
                    info.component_path = Some(import_info.specifier.clone());
                    // For namespace imports (import * as x), the export is just the property name
                    // For default imports (import x from), the export is "default.Property"
                    if import_info.is_namespace {
                        info.component_export = Some(property.to_string());
                    } else {
                        // Default or named import - prepend the original export name
                        info.component_export =
                            Some(format!("{}.{}", import_info.export_name, property));
                    }
                }
            } else if let Some(import_info) = self.component_imports.get(name) {
                info.component_path = Some(import_info.specifier.clone());
                info.component_export = Some(import_info.export_name.clone());
            }
        }

        // Resolve component path and export for server:defer components.
        // Use resolve_specifier to match the Go compiler's ResolveIdForMatch behaviour —
        // the resolved path must match the key used in serverIslandNameMap.
        if let Some(info) = &mut server_defer_info {
            if let Some((namespace, property)) = name.split_once('.') {
                if let Some(import_info) = self.component_imports.get(namespace) {
                    info.component_path =
                        Some(self.options.resolve_specifier(&import_info.specifier));
                    info.component_export = if import_info.is_namespace {
                        Some(property.to_string())
                    } else {
                        Some(format!("{}.{}", import_info.export_name, property))
                    };
                }
            } else if let Some(import_info) = self.component_imports.get(name) {
                info.component_path = Some(self.options.resolve_specifier(&import_info.specifier));
                info.component_export = Some(import_info.export_name.clone());
            }
        }

        let js = self.js;
        let reference = if hydration_info
            .as_ref()
            .is_some_and(|h| h.directive.is_client_only())
        {
            js.0.expression_null_literal(SPAN)
        } else if is_custom {
            js.string(name)
        } else {
            js.component_reference(name)
        };
        // Determine if this component should receive a scope identifier.
        // Like the Go compiler, inject scope into all components (PascalCase and custom elements)
        // that are not in the NeverScopedElements list.
        let scope_id = self.scope_id_for(name);

        // Custom elements are emitted as component props, so attach their source location
        // to the props for tooling.
        let source_annotation = if is_custom && self.options.annotate_source_file {
            self.options.filename.as_ref().map(|filename| {
                let (line, column) =
                    source_location(self.source_text, el.opening_element.span.start + 1);
                (filename.clone(), format!("{line}:{column}"))
            })
        } else {
            None
        };

        // Components always receive slot as a prop.
        // Only HTML elements have the slot attribute stripped when inside named slots.
        let prev_skip_slot = self.skip_slot_attribute;
        self.skip_slot_attribute = false;

        let (props, set_directive) = self.component_props(
            &mut el.opening_element.attributes,
            hydration_info.as_ref(),
            server_defer_info.as_ref(),
            scope_id.as_ref(),
            ComponentAttributeOptions {
                is_custom,
                source_annotation: source_annotation
                    .as_ref()
                    .map(|(filename, location)| (filename.as_str(), location.as_str())),
            },
        );

        let mut args = vec![js.id(runtime::RESULT), js.string(name), reference, props];
        if let Some(attr) = set_directive {
            let template = self.render(|s| s.print_set_directive(attr, true));
            let slot = self.slot(template, self.scan_result.has_await);
            args.push(js.object([js.prop(attr.name.span(), "default", slot)]));
        } else if !el.children.is_empty() {
            args.push(if is_custom {
                self.default_slot(&mut el.children)
            } else {
                self.component_slots(&mut el.children)
            });
        }
        self.skip_slot_attribute = prev_skip_slot;
        // Oxc uses the span text as the source map name. Exclude trivia between members.
        let mut span = el.opening_element.name.span();
        if span.size() as usize != name.len()
            && let Some((root, _)) = name.split_once('.')
        {
            span.end = span.start + root.len() as u32;
        }
        self.interpolate(js.call_at(span, runtime::RENDER_COMPONENT, args));
        if is_raw {
            self.raw_element_depth -= 1;
        }
    }

    fn component_props<'b>(
        &mut self,
        attrs: &'b mut [JSXAttributeItem<'a>],
        hydration: Option<&HydrationInfo>,
        server_defer: Option<&ServerDeferInfo>,
        scope_id: Option<&ScopeId>,
        options: ComponentAttributeOptions<'_>,
    ) -> (Expression<'a>, Option<&'b JSXAttribute<'a>>) {
        let js = self.js;
        let mut props = Vec::new();
        let ComponentAttributeOptions {
            is_custom,
            source_annotation,
        } = options;

        let inject_define_vars = is_custom && !self.define_vars_values.is_empty();

        // Track whether the scope class was merged into an existing class attribute
        let mut scope_injected = false;

        // Track whether `define:vars` was merged into an existing `style` attribute.
        let mut define_vars_style_injected = false;

        // Determine the scope class string (for class/where strategy only)
        let scope_class = scope_id.and_then(|sid| {
            if sid.is_attribute_strategy() {
                None
            } else {
                Some(sid.class_value())
            }
        });

        let mut set_directive: Option<&JSXAttribute<'a>> = None;
        let mut invalid_set = false;
        let mut transition_name = None;
        let mut transition_animate = None;
        let mut transition_persist = None;
        let mut transition_persist_props = None;
        for attr in attrs.iter_mut() {
            match attr {
                JSXAttributeItem::Attribute(attr) => {
                    let name = get_jsx_attribute_name(&attr.name);

                    // Skip slot attribute when skip_slot_attribute is true
                    if name == "slot" && self.skip_slot_attribute {
                        continue;
                    }

                    if name == "set:html" || name == "set:text" {
                        if set_directive.is_some() {
                            continue;
                        }
                        if !invalid_set && Self::has_directive_value(attr) {
                            set_directive = Some(attr);
                            continue;
                        }
                        invalid_set = true;
                    }

                    if let Some(directive) = name.strip_prefix("transition:") {
                        let attr: &JSXAttribute = attr;
                        match directive {
                            "name" => transition_name = Some(attr),
                            "animate" => transition_animate = Some(attr),
                            "persist" => transition_persist = Some(attr),
                            "persist-props" => transition_persist_props = Some(attr),
                            _ => {}
                        }
                        continue;
                    }

                    // Skip is:raw directive
                    if name == "is:raw" {
                        continue;
                    }

                    // Skip server:defer directive
                    if name == "server:defer" {
                        continue;
                    }

                    // Merge `define:vars` into an existing `style` prop on custom elements.
                    if inject_define_vars && name == "style" {
                        props.push(js.prop(attr.span, "style", self.define_vars_style_value(attr)));
                        define_vars_style_injected = true;
                        continue;
                    }

                    let value = if !scope_injected
                        && (name == "class" || (!is_custom && name == "className"))
                        && let Some(sc) = &scope_class
                    {
                        scope_injected = true;
                        match &mut attr.value {
                            Some(JSXAttributeValue::StringLiteral(lit))
                                if !lit.value.is_empty() =>
                            {
                                self.component_string(lit.span, &format!("{} {sc}", lit.value))
                            }
                            Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                                js.scoped_class(self.take_jsx_value(&mut expr.expression), sc)
                            }
                            _ => js.string(sc),
                        }
                    } else {
                        match &mut attr.value {
                            Some(JSXAttributeValue::StringLiteral(lit)) => {
                                self.component_string(lit.span, lit.value.as_str())
                            }
                            Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                                self.take_jsx_value(&mut expr.expression)
                            }
                            _ => self.attr_value(attr),
                        }
                    };
                    props.push(js.prop(attr.span, &name, value));
                }
                JSXAttributeItem::SpreadAttribute(spread) => {
                    props.push(js.0.object_property_kind_spread_property(
                        spread.span,
                        self.lower_expression(spread.argument.take_in(self.allocator), &[]),
                    ));
                }
            }
        }
        // Emit transition attributes after ordinary props.
        if let Some(attr) = transition_name.or(transition_animate) {
            props.push(js.prop(
                attr.span,
                "data-astro-transition-scope",
                self.transition(attr.name.span(), transition_name, transition_animate),
            ));
        }
        if let Some(attr) = transition_persist_props {
            props.push(js.prop(
                attr.span,
                "data-astro-transition-persist-props",
                self.transition_value(Some(attr)),
            ));
        }
        if let Some(attr) = transition_persist {
            let id = if jsx_attribute_value_is_empty(attr) {
                transition_name
            } else {
                Some(attr)
            };
            let value = if let Some(id) = id {
                match &id.value {
                    Some(JSXAttributeValue::StringLiteral(lit)) => {
                        self.component_string(lit.span, lit.value.as_str())
                    }
                    _ => self.attr_value(id),
                }
            } else {
                js.call_at(
                    attr.name.span(),
                    runtime::CREATE_TRANSITION_SCOPE,
                    [
                        js.id(runtime::RESULT),
                        js.string(&self.generate_transition_hash()),
                    ],
                )
            };
            props.push(js.prop(attr.span, "data-astro-transition-persist", value));
        }
        if let Some(sid) = scope_id {
            if sid.is_attribute_strategy() {
                props.push(js.prop(
                    SPAN,
                    &sid.data_attr_name(),
                    js.0.expression_boolean_literal(SPAN, true),
                ));
            } else if !scope_injected {
                props.push(js.prop(SPAN, "class", js.string(&sid.class_value())));
            }
        }
        if inject_define_vars && !define_vars_style_injected {
            props.push(js.prop(SPAN, "style", js.id("$$definedVars")));
        }
        if let Some((filename, location)) = source_annotation {
            props.push(js.prop(SPAN, "data-astro-source-file", js.string(filename)));
            props.push(js.prop(SPAN, "data-astro-source-loc", js.string(location)));
        }
        if let Some(h) = hydration {
            // Oxc coalesces consecutive mappings to the same position across lines.
            // Map the keys to the directive name and the values to the full attribute.
            let name_span = h.span.shrink_left("client:".len() as u32);
            props.push(js.prop(
                name_span,
                "client:component-hydration",
                js.string_at(h.span, h.directive.name()),
            ));
            if let Some(path) = &h.component_path {
                let value = if h.directive.is_client_only() && !self.options.has_resolve_path() {
                    js.call_method(
                        js.0.expression_identifier(h.span, "$$metadata"),
                        "resolvePath",
                        [js.string(path)],
                    )
                } else {
                    js.string_at(h.span, path)
                };
                props.push(js.prop(name_span, "client:component-path", value));
            }
            if let Some(export) = &h.component_export {
                props.push(js.prop(
                    name_span,
                    "client:component-export",
                    js.string_at(h.span, export),
                ));
            }
        }
        if let Some(server) = server_defer {
            props.push(js.prop(SPAN, "server:component-directive", js.string("defer")));
            if let Some(path) = &server.component_path {
                props.push(js.prop(SPAN, "server:component-path", js.string(path)));
            }
            if let Some(export) = &server.component_export {
                props.push(js.prop(SPAN, "server:component-export", js.string(export)));
            }
        }
        (js.object(props), set_directive)
    }

    // Quoted component props and slot names admit JavaScript escapes as well as literal backslashes.
    pub(super) fn component_string(&self, span: Span, value: &str) -> Expression<'a> {
        let a = self.js.0;
        if super::escape::has_js_escape(value) {
            let escaped = super::escape::escape_double_quotes_keeping_escapes(value);
            let literal = self
                .allocator
                .alloc_concat_strs_array(["\"", &escaped, "\""]);
            if let Ok(Expression::StringLiteral(mut lit)) =
                oxc_parser::Parser::new(self.allocator, literal, oxc_span::SourceType::ts())
                    .parse_expression()
            {
                lit.span = span;
                return Expression::StringLiteral(lit);
            }
        }
        a.expression_string_literal(span, a.atom(value), None)
    }

    pub(super) fn attr_value(&mut self, attr: &JSXAttribute<'a>) -> Expression<'a> {
        match &attr.value {
            None => self.js.0.expression_boolean_literal(SPAN, true),
            Some(JSXAttributeValue::StringLiteral(lit)) => self
                .js
                .0
                .expression_string_literal(lit.span, lit.value, None),
            Some(JSXAttributeValue::ExpressionContainer(expr)) => self.jsx_value(&expr.expression),
            Some(JSXAttributeValue::Element(_)) => self.js.string("[JSX]"),
            Some(JSXAttributeValue::Fragment(_)) => self.js.string("[Fragment]"),
        }
    }
}
