//! Astro code printer.
//!
//! Transforms an `AstroRoot` AST into JavaScript code compatible with the Astro runtime.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use oxc_allocator::Allocator;
use oxc_ast::AstBuilder;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use rustc_hash::FxHashMap;

use crate::options::CompactMode;
use crate::scanner::{
    AstroScanner, ScanResult, get_jsx_element_name, is_component_name, is_custom_element,
    is_equal_jsx_attribute_name, is_extracted_hoisted_script,
};
use crate::{Diagnostic, SourcemapOption, TransformOptions};
use whitespace::{TextPosition, collapse_html, collapse_jsx};

/// Records whether an AST subtree contains a construct that needs an `async`
/// context: an `await` expression, `for await...of`, or `await using`.
#[derive(Default)]
struct AwaitDetector {
    found: bool,
}

impl<'a> Visit<'a> for AwaitDetector {
    fn visit_await_expression(&mut self, _it: &AwaitExpression<'a>) {
        // One `await` is enough to make the function async; no need to recurse.
        self.found = true;
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        self.found |= it.r#await;
        if !self.found {
            walk::walk_for_of_statement(self, it);
        }
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        self.found |= it.kind == VariableDeclarationKind::AwaitUsing;
        if !self.found {
            walk::walk_variable_declaration(self, it);
        }
    }
}

impl AwaitDetector {
    /// Subtree checks used to decide whether a slot callback must be `async`.
    /// Scanning the whole subtree (a superset of the slot's own scope) can
    /// over-mark but never under-mark. An `await` left in a non-`async` callback
    /// would be invalid JS.
    fn found_in_child<'a>(child: &JSXChild<'a>) -> bool {
        let mut detector = Self::default();
        detector.visit_jsx_child(child);
        detector.found
    }

    fn found_in_element<'a>(el: &JSXElement<'a>) -> bool {
        let mut detector = Self::default();
        detector.visit_jsx_element(el);
        detector.found
    }

    fn found_in_children<'a>(children: &[JSXChild<'a>]) -> bool {
        children.iter().any(Self::found_in_child)
    }

    fn found_in_refs<'a>(children: &[&mut JSXChild<'a>]) -> bool {
        children.iter().any(|child| Self::found_in_child(child))
    }
}

mod components;
mod elements;
mod escape;
mod expressions;
mod js;
mod module;
pub mod result;
mod slots;
mod style;
mod whitespace;

#[cfg(test)]
mod printer_tests;
mod sourcemap_builder;
#[cfg(test)]
mod sourcemap_tests;
mod typescript;

// Re-export public result types at the `printer` level so that `lib.rs`
// can `pub use printer::{...}` without reaching into `result`.
pub use result::{
    HoistedScriptType, TransformResult, TransformResultHoistedScript,
    TransformResultHydratedComponent,
};

// Re-export public style types at the `printer` level.
pub use style::{StyleBlock, extract_styles};

// Bring escape helpers into scope for use inside this file.
use escape::{escape_style_end_tags, escape_template_literal};

// Bring element helpers into scope for use inside this file.
use elements::is_head_element;

/// Runtime function names used in generated code.
mod runtime {
    pub const FRAGMENT: &str = "Fragment";
    pub const RENDER: &str = "$$render";
    pub const CREATE_ASTRO: &str = "$$createAstro";
    pub const CREATE_COMPONENT: &str = "$$createComponent";
    pub const RENDER_COMPONENT: &str = "$$renderComponent";
    pub const RENDER_HEAD: &str = "$$renderHead";
    pub const MAYBE_RENDER_HEAD: &str = "$$maybeRenderHead";
    pub const UNESCAPE_HTML: &str = "$$unescapeHTML";
    pub const RENDER_SLOT: &str = "$$renderSlot";
    pub const MERGE_SLOTS: &str = "$$mergeSlots";
    pub const ADD_ATTRIBUTE: &str = "$$addAttribute";
    pub const SPREAD_ATTRIBUTES: &str = "$$spreadAttributes";
    pub const DEFINE_STYLE_VARS: &str = "$$defineStyleVars";
    pub const DEFINE_SCRIPT_VARS: &str = "$$defineScriptVars";
    pub const RENDER_TRANSITION: &str = "$$renderTransition";
    pub const CREATE_TRANSITION_SCOPE: &str = "$$createTransitionScope";
    pub const RENDER_SCRIPT: &str = "$$renderScript";
    pub const TEMPLATE_ENTER: &str = "$$templateEnter";
    pub const TEMPLATE_EXIT: &str = "$$templateExit";
    pub const CREATE_METADATA: &str = "$$createMetadata";
    pub const RESULT: &str = "$$result";
}

/// Transform an Astro AST into JavaScript code.
///
/// This is the primary entry point for code generation. It runs the scanner
/// (analysis pass), lowers the template to an Oxc program, then strips
/// TypeScript before printing JavaScript.
///
/// ```ignore
/// let allocator = Allocator::default();
/// let ret = Parser::new(&allocator, source, SourceType::astro()).parse_astro();
/// let result = transform(&allocator, source, options, &ret.root);
/// println!("{}", result.code);
/// ```
pub fn transform<'a>(
    allocator: &'a Allocator,
    source_text: &'a str,
    options: TransformOptions,
    root: &'a AstroRoot<'a>,
) -> TransformResult {
    let scan_result = AstroScanner::new(allocator).scan(root);
    let codegen = AstroCodegen::new(allocator, source_text, options, scan_result);
    codegen.build(root)
}

/// Astro code generator.
///
/// Transforms an `AstroRoot` AST into JavaScript code that can be executed
/// by the Astro runtime.
pub struct AstroCodegen<'a> {
    allocator: &'a Allocator,
    options: TransformOptions,
    diagnostics: Vec<Diagnostic>,
    js: js::Js<'a>,
    template: expressions::Template<'a>,
    /// Source text of the original Astro file
    source_text: &'a str,
    /// Result from the scanner pass
    scan_result: ScanResult,
    /// Track if we're inside head element
    in_head: bool,
    /// Track if we've already inserted $$maybeRenderHead or $$renderHead
    render_head_inserted: bool,
    /// Track if we've seen an explicit <head> element (which uses $$renderHead)
    has_explicit_head: bool,
    /// Collected module imports for metadata
    module_imports: Vec<ModuleImport<'a>>,
    /// Map of component names to their import specifiers (for client:only resolution)
    component_imports: FxHashMap<String, ComponentImportInfo>,
    /// When true, skip printing slot="..." attributes on elements (used for conditional slots)
    skip_slot_attribute: bool,
    /// Hoisted scripts in URL index order, including calls deferred to the end of the component.
    script_spans: Vec<Span>,
    /// Counter for generating unique transition hashes
    transition_counter: usize,
    /// Base hash for the source file (computed once)
    source_hash: String,
    /// Collected CSS strings from extracted `<style>` elements (scoped).
    /// Each entry corresponds to one `<style>` tag.
    extracted_css: Vec<String>,
    /// Whether any style was scoped (i.e., at least one non-global, non-inline style exists).
    has_scoped_styles: bool,
    /// Tracks whether we're inside an element that prevents style hoisting
    /// (svg, noscript, template).
    in_non_hoistable: bool,
    /// Tracks whether we're inside a `{...}` expression. Astro treats an
    /// expression as a `<template>` node, which makes nested `<style>` elements
    /// non-hoistable (rendered inline). Unlike [`Self::in_non_hoistable`], this
    /// does NOT prevent `<script>` hoisting; the Go compiler still hoists
    /// scripts inside expressions.
    in_expression: bool,
    /// Depth counter for raw elements (`<pre>`, `<textarea>`, `<script>`,
    /// `<style>`, `is:raw`, …). When > 0, whitespace collapsing is disabled
    /// for all descendant text nodes.
    raw_element_depth: usize,
    /// Collected `define:vars` expression values from `<style>` elements.
    define_vars_values: Vec<(Span, Expression<'a>)>,
    /// Counter for the current extractable style index during prescan.
    /// Used to look up preprocessed style content from `options.preprocessed_styles`.
    style_extraction_index: usize,
}

/// Information about an imported module for metadata.
#[derive(Debug)]
struct ModuleImport<'a> {
    specifier: String,
    /// Variable name for the namespace import (e.g., `$$module1`)
    namespace_var: &'a str,
    assertion: Option<&'a WithClause<'a>>,
}

/// Information about an imported component.
#[derive(Debug, Clone)]
struct ComponentImportInfo {
    /// The import specifier (e.g., `"../components"`)
    specifier: String,
    /// The export name (`"default"` for default imports, otherwise the named export)
    export_name: String,
    /// Whether this is a namespace import (`import * as x`)
    is_namespace: bool,
}

impl<'a> AstroCodegen<'a> {
    /// Create a new Astro codegen instance.
    ///
    /// The `scan_result` must be obtained by running [`AstroScanner`] on the
    /// same `AstroRoot` that will be passed to [`build`](Self::build).
    pub fn new(
        allocator: &'a Allocator,
        source_text: &'a str,
        options: TransformOptions,
        scan_result: ScanResult,
    ) -> Self {
        // Compute base hash for the source file.
        // Use normalizedFilename (like Go's compiler) so that different files
        // with identical content get different scope hashes.  Fall back to
        // source text only when no filename is supplied (i.e. "<stdin>").
        let hash_input = options
            .normalized_filename
            .as_deref()
            .or(options.filename.as_deref())
            .filter(|s| *s != "<stdin>")
            .unwrap_or(source_text);
        let source_hash = {
            let mut hasher = DefaultHasher::new();
            hash_input.hash(&mut hasher);
            Self::to_base32_like(hasher.finish())
        };

        Self {
            allocator,
            options,
            diagnostics: Vec::new(),
            js: js::Js(AstBuilder::new(allocator)),
            template: Default::default(),
            source_text,
            scan_result,
            in_head: false,
            render_head_inserted: false,
            has_explicit_head: false,
            module_imports: Vec::new(),
            component_imports: FxHashMap::default(),
            skip_slot_attribute: false,
            script_spans: Vec::new(),
            transition_counter: 0,
            source_hash,
            extracted_css: Vec::new(),
            has_scoped_styles: false,
            in_non_hoistable: false,
            in_expression: false,
            raw_element_depth: 0,
            define_vars_values: Vec::new(),
            style_extraction_index: 0,
        }
    }

    /// Convert a u64 hash to a lowercase alphanumeric string (similar to base32).
    pub(super) fn to_base32_like(hash: u64) -> String {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
        let mut result = String::with_capacity(8);
        let mut h = hash;
        for _ in 0..8 {
            result.push(ALPHABET[(h & 0x1f) as usize] as char);
            h >>= 5;
        }
        result
    }

    /// Resolve a component name (possibly dot-notation like `"Two.someName"`) to
    /// its metadata, looking up the root import name in `component_imports`.
    fn resolve_component_metadata(
        &self,
        component_name: &str,
    ) -> Option<TransformResultHydratedComponent> {
        if let Some(dot_pos) = component_name.find('.') {
            let root = &component_name[..dot_pos];
            let rest = &component_name[dot_pos + 1..];

            let info = self.component_imports.get(root)?;
            let export_name = if info.is_namespace {
                rest.to_string()
            } else if info.export_name == "default" {
                format!("default.{rest}")
            } else {
                component_name.to_string()
            };

            let resolved_path = self.options.resolve_specifier(&info.specifier);
            Some(TransformResultHydratedComponent {
                export_name,
                local_name: component_name.to_string(),
                specifier: info.specifier.clone(),
                resolved_path,
            })
        } else {
            let info = self.component_imports.get(component_name)?;
            let resolved_path = self.options.resolve_specifier(&info.specifier);
            Some(TransformResultHydratedComponent {
                export_name: info.export_name.clone(),
                local_name: component_name.to_string(),
                specifier: info.specifier.clone(),
                resolved_path,
            })
        }
    }

    /// Build the JavaScript output from an Astro AST.
    pub fn build(mut self, root: &'a AstroRoot<'a>) -> TransformResult {
        let program = self.program(root);

        let scripts = self.scan_result.hoisted_scripts.clone();

        // Build public hydrated components from internal representation
        let hydrated_components = self
            .scan_result
            .hydrated_components
            .iter()
            .filter_map(|h| self.resolve_component_metadata(&h.name))
            .collect();

        // Build public client-only components from scanner's full names
        let client_only_components = self
            .scan_result
            .client_only_components
            .iter()
            .filter_map(|h| self.resolve_component_metadata(&h.name))
            .collect();

        // Build public server components from internal representation
        let server_components = self
            .scan_result
            .server_deferred_components
            .iter()
            .filter_map(|h| {
                let mut meta = self.resolve_component_metadata(&h.name)?;
                meta.local_name.clone_from(&h.name);
                Some(meta)
            })
            .collect();

        // propagation is true for transition directives AND server:defer components.
        let propagation = self.scan_result.uses_transitions
            || !self.scan_result.server_deferred_components.is_empty();
        let contains_head = self.has_explicit_head;
        let scope = self.source_hash.clone();
        let path = self.options.filename.as_deref().unwrap_or("<stdin>");
        let (mut code, sourcemap) = typescript::generate(
            self.allocator,
            program,
            self.options.sourcemap.is_enabled().then_some(path),
        );
        let sourcemap =
            sourcemap.map(|map| sourcemap_builder::normalize(map, self.source_text, path));

        // Apply sourcemap mode: inline, both, or external.
        let sourcemap_mode = self.options.sourcemap;
        let map = match (sourcemap, sourcemap_mode) {
            (Some(sm), SourcemapOption::Inline) => {
                code.push_str("\n//# sourceMappingURL=");
                code.push_str(&sm.to_data_url());
                String::new()
            }
            (Some(sm), SourcemapOption::Both) => {
                let json = sm.to_json_string();
                code.push_str("\n//# sourceMappingURL=");
                code.push_str(&sm.to_data_url());
                json
            }
            (Some(sm), _) => sm.to_json_string(),
            (None, _) => String::new(),
        };

        let css = std::mem::take(&mut self.extracted_css);

        TransformResult {
            code,
            map,
            scope,
            style_error: Vec::new(),
            diagnostics: self.diagnostics,
            css,
            scripts,
            hydrated_components,
            client_only_components,
            server_components,
            contains_head,
            propagation,
        }
    }
    /// Split frontmatter into three categories:
    /// - imports: import declarations (hoisted to top of module)
    /// - exports: export declarations (hoisted after metadata, before component)
    /// - other: regular statements (inside component function)
    fn split_frontmatter(
        &mut self,
        frontmatter: Option<&'a AstroFrontmatter<'a>>,
    ) -> (
        Vec<&'a Statement<'a>>,
        Vec<&'a Statement<'a>>,
        Vec<&'a Statement<'a>>,
    ) {
        let mut imports = Vec::new();
        let mut exports = Vec::new();
        let mut other = Vec::new();

        let Some(fm) = frontmatter else {
            return (imports, exports, other);
        };
        for stmt in &fm.program.body {
            let import = match stmt {
                Statement::ImportDeclaration(import) => import,
                Statement::ExportNamedDeclaration(_)
                | Statement::ExportDefaultDeclaration(_)
                | Statement::ExportAllDeclaration(_) => {
                    exports.push(stmt);
                    continue;
                }
                _ => {
                    other.push(stmt);
                    continue;
                }
            };
            if import.import_kind == ImportOrExportKind::Type {
                imports.push(stmt);
                continue;
            }

            let source = import.source.value.as_str();
            if let Some(specifiers) = &import.specifiers {
                for spec in specifiers {
                    let (export_name, is_namespace) = match spec {
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => ("default", false),
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => ("*", true),
                        ImportDeclarationSpecifier::ImportSpecifier(named) => {
                            (named.imported.name().as_str(), false)
                        }
                    };
                    self.component_imports.insert(
                        spec.local().name.to_string(),
                        ComponentImportInfo {
                            specifier: source.to_string(),
                            export_name: export_name.to_string(),
                            is_namespace,
                        },
                    );
                }

                // Mixed imports and bindings also referenced by server code must stay in the module.
                if !specifiers.is_empty()
                    && specifiers.iter().all(|spec| {
                        let local = spec.local().name.as_str();
                        self.scan_result.client_only_component_names.contains(local)
                            && !self.scan_result.referenced_bindings.contains(local)
                    })
                {
                    continue;
                }
            }

            imports.push(stmt);
            let is_bare_css_import = import.specifiers.is_none() && is_css_specifier(source);
            if !self.options.has_resolve_path() && !is_bare_css_import {
                self.module_imports.push(ModuleImport {
                    specifier: source.to_string(),
                    namespace_var: self
                        .allocator
                        .alloc_str(&format!("$$module{}", self.module_imports.len() + 1)),
                    assertion: import.with_clause.as_deref(),
                });
            }
        }

        (imports, exports, other)
    }

    fn print_inline_component_styles(&mut self) {
        for index in 0..self.extracted_css.len() {
            let style = self.extracted_css[index].clone();
            let style = escape_style_end_tags(&style);
            self.print("<style>");
            self.print(&escape_template_literal(&style));
            self.print("</style>");
        }
    }

    /// Print JSX children, skipping leading (and in compact mode, trailing)
    /// whitespace-only text nodes.
    fn print_jsx_body_children(&mut self, children: &mut [JSXChild<'a>]) {
        // Find the index of the first non-whitespace-only non-doctype child
        let first_real_idx = children.iter().position(|c| match c {
            JSXChild::Text(t) => !t.value.trim().is_empty(),
            JSXChild::AstroDoctype(_) => false,
            _ => true,
        });
        let remaining = match first_real_idx {
            Some(i) => &mut children[i..],
            None => return, // all whitespace / doctypes
        };

        // Trailing whitespace at the template root is not content, and neither is
        // the whitespace that trails the last real element before an extracted one.
        let last_real_idx = remaining
            .iter()
            .rposition(|c| match c {
                JSXChild::Text(t) => !t.value.trim().is_empty(),
                JSXChild::AstroDoctype(_) | JSXChild::AstroScript(_) => false,
                _ => !self.is_extracted_child(c),
            })
            .map(|i| i + 1) // exclusive end
            .unwrap_or(remaining.len());
        let remaining = &mut remaining[..last_real_idx];

        // The newline a source file usually ends with must not reach the template.
        match remaining.split_last_mut() {
            Some((JSXChild::Text(text), rest)) => {
                self.print_jsx_children_compact(rest);
                let trimmed = text.value.trim_end();
                if !trimmed.is_empty() {
                    self.print(&escape_template_literal(trimmed));
                }
            }
            // One slice: the last child must stay a sibling of the whitespace before it.
            Some(_) => self.print_jsx_children_compact(remaining),
            None => {}
        }
    }

    /// Check if we need to insert `$$maybeRenderHead` at the start of the template.
    fn needs_maybe_render_head_at_start(&self, body: &[JSXChild<'a>]) -> bool {
        if self.render_head_inserted || self.has_explicit_head {
            return false;
        }

        for child in body {
            match child {
                JSXChild::Text(text) => {
                    if text.value.trim().is_empty() {
                        continue;
                    }
                    return false;
                }
                JSXChild::Element(el) => {
                    let name = get_jsx_element_name(&el.opening_element.name);
                    if name == "html" {
                        return false;
                    }
                    if name == "slot" {
                        return false;
                    }
                    if name == "script"
                        && el
                            .children
                            .iter()
                            .any(|c| matches!(c, JSXChild::AstroScript(_)))
                    {
                        continue;
                    }
                    return !is_component_name(&name)
                        && !is_custom_element(&name)
                        && !is_head_element(&name);
                }
                JSXChild::Fragment(_) | JSXChild::ExpressionContainer(_) => {
                    return false;
                }
                _ => {}
            }
        }
        false
    }

    /// Check if this element needs `$$maybeRenderHead` inserted before it.
    fn needs_render_head(&self, name: &str) -> bool {
        if self.render_head_inserted || self.in_head {
            return false;
        }
        if is_component_name(name) {
            return false;
        }
        if is_custom_element(name) {
            return false;
        }
        if is_head_element(name) {
            return false;
        }
        if name == "body" && self.has_explicit_head {
            return false;
        }
        true
    }

    /// Insert `$$maybeRenderHead` if needed before an HTML element.
    fn maybe_insert_render_head(&mut self, name: &str) {
        if self.needs_render_head(name) {
            self.interpolate(
                self.js
                    .call(runtime::MAYBE_RENDER_HEAD, [self.js.id(runtime::RESULT)]),
            );
            self.render_head_inserted = true;
        }
    }

    /// Dispatch printing a single JSX child node.
    fn print_jsx_child(&mut self, child: &mut JSXChild<'a>) {
        match child {
            JSXChild::Text(text) => {
                self.print(&escape_template_literal(text.value.as_str()));
            }
            JSXChild::Element(el) => {
                self.print_jsx_element(el);
            }
            JSXChild::Fragment(frag) => {
                self.print_jsx_fragment(frag);
            }
            JSXChild::ExpressionContainer(expr) => {
                self.print_jsx_expression_container(expr);
            }
            JSXChild::Spread(spread) => {
                self.print_jsx_spread_child(spread);
            }
            JSXChild::AstroScript(_script) => {
                // AstroScript children are handled at the element level (print_html_element)
                // where we have access to the parent element's spans to derive the content range.
            }
            JSXChild::AstroDoctype(_doctype) => {
                // Doctype is typically stripped in the output
            }
            JSXChild::AstroComment(comment) => {
                self.print("<!--");
                self.print(&escape_template_literal(comment.value.as_str()));
                self.print("-->");
            }
        }
    }

    fn print_jsx_text_with_pos(&mut self, text: &JSXText<'a>, pos: TextPosition) {
        let value = text.value.as_str();
        match self.options.compact {
            CompactMode::Disabled => {
                self.print(&escape_template_literal(value));
            }
            CompactMode::Html => {
                let in_raw = self.raw_element_depth > 0;
                let in_insensitive = self.in_head;
                if let Some(collapsed) = collapse_html(value, in_raw, in_insensitive, pos) {
                    self.print(&escape_template_literal(&collapsed));
                }
            }
            CompactMode::Jsx => {
                let in_raw = self.raw_element_depth > 0;
                if let Some(collapsed) = collapse_jsx(value, in_raw) {
                    self.print(&escape_template_literal(&collapsed));
                }
            }
        }
    }

    /// Print JSX children with compact-mode sibling awareness.
    ///
    /// When compact mode is active, this method provides each text node with
    /// context about its siblings (lone child detection, whitespace-insensitive
    /// parent).  When compact is disabled, it falls through to `print_jsx_child`.
    fn print_jsx_children_compact(&mut self, children: &mut [JSXChild<'a>]) {
        let mut refs: Vec<_> = children.iter_mut().collect();
        self.print_jsx_children_compact_refs(&mut refs, false);
    }

    fn print_jsx_children_compact_refs(
        &mut self,
        children: &mut [&mut JSXChild<'a>],
        in_slot_body: bool,
    ) {
        let compact = self.options.compact;

        // Pre-compute which children will be extracted (produce no output),
        // so we can exclude them from whitespace decisions.
        let extracted: Vec<bool> = children
            .iter()
            .map(|c| self.is_extracted_child(c))
            .collect();

        if compact == CompactMode::Disabled {
            for i in 0..children.len() {
                if let JSXChild::Text(text) = &*children[i] {
                    // Skip whitespace-only text nodes at the edge of visible content,
                    // but never inside <pre> and friends, where every byte is significant.
                    if self.raw_element_depth == 0
                        && text.value.as_str().chars().all(|c| c.is_ascii_whitespace())
                        && is_edge_whitespace(children, &extracted, i)
                    {
                        continue;
                    }
                }

                self.print_jsx_child(children[i]);
            }
            return;
        }

        // A comment is emitted, but invisible, so space beside it separates nothing.
        let invisible: Vec<bool> = children
            .iter()
            .enumerate()
            .map(|(i, c)| {
                extracted[i]
                    || self.is_hoisted_script_child(c)
                    || matches!(c, JSXChild::AstroComment(_))
            })
            .collect();

        let visible_count = children
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                !matches!(c, JSXChild::AstroScript(_) | JSXChild::AstroDoctype(_)) && !invisible[*i]
            })
            .count();

        for i in 0..children.len() {
            if let JSXChild::Text(text) = &*children[i] {
                // Skip whitespace-only text nodes at the edge of visible content,
                // but never inside <pre> and friends, where every byte is significant.
                if self.raw_element_depth == 0
                    && text.value.as_str().chars().all(|c| c.is_ascii_whitespace())
                    && is_edge_whitespace(children, &invisible, i)
                {
                    continue;
                }
                // A component may render `<slot />` into a whitespace-sensitive context.
                if in_slot_body && compact == CompactMode::Jsx && !text.value.trim().is_empty() {
                    self.print_jsx_child(children[i]);
                    continue;
                }
                let is_lone = visible_count == 1;
                let pos = TextPosition {
                    is_lone_child: is_lone,
                };
                self.print_jsx_text_with_pos(text, pos);
            } else {
                self.print_jsx_child(children[i]);
            }
        }
    }

    /// Check if a JSX child is a `<script>` hoisted into the bundle. Its
    /// `$$renderScript` call renders no visible HTML, and nothing at all once the
    /// script has been deduplicated across component instances.
    fn is_hoisted_script_child(&self, child: &JSXChild<'a>) -> bool {
        let JSXChild::Element(el) = child else {
            return false;
        };
        get_jsx_element_name(&el.opening_element.name) == "script"
            && !self.in_non_hoistable
            && is_extracted_hoisted_script(el)
    }

    /// Check if a JSX child will be completely removed from output (extracted).
    /// Currently this only covers `<style>` elements that will be extracted
    /// (not `is:inline`, not inside svg/noscript/template).
    /// Note: hoisted `<script>` elements still emit `$$renderScript` calls,
    /// so they are NOT considered fully extracted.
    fn is_extracted_child(&self, child: &JSXChild<'a>) -> bool {
        if let JSXChild::Element(el) = child {
            let name = get_jsx_element_name(&el.opening_element.name);
            name == "style"
                && !self.in_non_hoistable
                && !self.in_expression
                && style::should_extract_style_element(el)
        } else {
            false
        }
    }

    /// Dispatch a JSX element to either component or HTML element printing.
    fn print_jsx_element(&mut self, el: &mut JSXElement<'a>) {
        let name = get_jsx_element_name(&el.opening_element.name);

        // Skip styles already pulled out by prescan. Those in svg/noscript/template
        // or a `{...}` expression are never extracted, so they fall through inline.
        if name == "style"
            && !self.in_non_hoistable
            && !self.in_expression
            && self.should_extract_style(el)
        {
            // Style was already extracted during prescan — just skip it from template
            return;
        }

        // Handle <script define:vars={...}> — these are rendered inline (not bundled
        // via $$renderScript) regardless of whether is:inline is present or not.
        // - Without type="module": IIFE wrapping  <script>(function(){${$$defineScriptVars({...})}...})();</script>
        // - With type="module": no IIFE (imports are illegal inside functions)
        //   <script type="module">${$$defineScriptVars({...})}...</script>
        if name == "script" {
            let define_vars_expr = el.opening_element.attributes.iter().find_map(|attr| {
                if let JSXAttributeItem::Attribute(attr) = attr
                    && is_equal_jsx_attribute_name(&attr.name, "define:vars")
                {
                    return match &attr.value {
                        Some(JSXAttributeValue::StringLiteral(lit)) => {
                            Some(self.js.string(lit.value.as_str()))
                        }
                        Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                            expr.expression.as_expression().map(|expr| self.lower(expr))
                        }
                        _ => None,
                    }
                    .map(|expr| (attr.name.span(), expr));
                }
                None
            });

            if let Some((span, define_vars_expr)) = define_vars_expr {
                let is_module = el.opening_element.attributes.iter().any(|attr| {
                    if let JSXAttributeItem::Attribute(attr) = attr
                        && is_equal_jsx_attribute_name(&attr.name, "type")
                        && let Some(JSXAttributeValue::StringLiteral(lit)) = &attr.value
                    {
                        return lit.value == "module";
                    }
                    false
                });

                // Get script content — either from JSXText children (raw text) or
                // from the raw source span when the child is an AstroScript (oxc
                // parsed the content as JS).
                let has_astro_script = el
                    .children
                    .iter()
                    .any(|c| matches!(c, JSXChild::AstroScript(_)));
                let text_content: String = if has_astro_script {
                    let start = el.opening_element.span.end as usize;
                    let end = el
                        .closing_element
                        .as_ref()
                        .map(|c| c.span.start as usize)
                        .unwrap_or(start);
                    self.source_text[start..end].to_string()
                } else {
                    el.children
                        .iter()
                        .filter_map(|child| {
                            if let JSXChild::Text(t) = child {
                                Some(t.value.as_str())
                            } else {
                                None
                            }
                        })
                        .collect()
                };

                // Print the opening tag with the element's remaining attributes
                // (`type="module"`, `data-astro-rerun`, `id`, `nonce`, …) —
                // print_html_attributes skips the compiler directives
                // (define:vars, is:inline, …) itself.
                self.print("<script");
                self.print_html_attributes(&mut el.opening_element, None, false);
                self.print(">");

                if !is_module {
                    self.print("(function(){");
                }
                self.interpolate(self.js.call_at(
                    span,
                    runtime::DEFINE_SCRIPT_VARS,
                    [define_vars_expr],
                ));
                self.print(&escape_template_literal(&text_content));
                if !is_module {
                    self.print("})();");
                }
                self.print("</script>");
                return;
            }
        }

        // Handle <script> elements that should be hoisted
        if name == "script" && !self.in_non_hoistable && is_extracted_hoisted_script(el) {
            let index = self.script_spans.len();
            self.script_spans.push(el.opening_element.name.span());

            if self.options.inline_component_assets {
                return;
            }

            self.render_script(index);
            return;
        }

        let is_component = is_component_name(&name);
        let is_custom = is_custom_element(&name);

        if is_component || is_custom {
            self.print_component_element(el, &name);
        } else {
            self.print_html_element(el, &name);
        }
    }
}

/// Check if a whitespace-only text node at position `idx` is at the edge of
/// visible content — i.e. there is nothing the reader can see, other than
/// whitespace, between it and the start/end of the children list.
///
/// `invisible` flags the children the reader cannot see at their position, whether
/// because nothing is emitted there (extracted `<style>`, hoisted `<script>`) or
/// because what is emitted renders nothing (HTML comments). Whitespace that only
/// separates such a child from an edge would show up as a spurious space, so the
/// scan looks straight through them.
fn is_edge_whitespace(children: &[&mut JSXChild<'_>], invisible: &[bool], idx: usize) -> bool {
    let is_ignorable = |i: usize, c: &JSXChild<'_>| -> bool {
        invisible[i]
            || matches!(c, JSXChild::AstroScript(_) | JSXChild::AstroDoctype(_))
            || matches!(c, JSXChild::Text(t) if t.value.as_str().chars().all(|ch| ch.is_ascii_whitespace()))
    };

    // Check if this text node is at the leading edge: all children before it
    // are ignorable, AND at least one of them is invisible.
    let before = &children[..idx];
    let at_leading_edge = !before.is_empty()
        && before.iter().enumerate().all(|(i, c)| is_ignorable(i, c))
        && before.iter().enumerate().any(|(i, _)| invisible[i]);
    if at_leading_edge {
        return true;
    }

    // Check if this text node is at the trailing edge: all children after it
    // are ignorable, AND at least one of them is invisible.
    let after = &children[idx + 1..];
    !after.is_empty()
        && after
            .iter()
            .enumerate()
            .all(|(j, c)| is_ignorable(idx + 1 + j, c))
        && after
            .iter()
            .enumerate()
            .any(|(j, _)| invisible[idx + 1 + j])
}

/// Check if an import specifier refers to a CSS file.
fn is_css_specifier(specifier: &str) -> bool {
    matches!(
        specifier.rsplit('.').next(),
        Some("css" | "pcss" | "postcss" | "sass" | "scss" | "styl" | "stylus" | "less")
    )
}

/// Derive the component variable name from the filename.
fn get_component_name(filename: Option<&str>) -> String {
    let Some(filename) = filename else {
        return "$$Component".to_string();
    };
    if filename.is_empty() {
        return "$$Component".to_string();
    }

    let part = filename.rsplit('/').next().unwrap_or("");
    if part.is_empty() {
        return "$$Component".to_string();
    }

    let stem = part.split('.').next().unwrap_or(part);
    if stem.is_empty() {
        return "$$Component".to_string();
    }

    let pascal = stem
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    let upper: String = first.to_uppercase().collect();
                    format!("{upper}{}", chars.as_str())
                }
                None => String::new(),
            }
        })
        .collect::<String>();

    if pascal.is_empty() || pascal == "Astro" {
        return "$$Component".to_string();
    }

    format!("$${pascal}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    pub(super) fn compile_astro_with_options(
        source: &str,
        options: TransformOptions,
    ) -> TransformResult {
        let allocator = Allocator::default();
        let source_type = SourceType::astro();
        let ret = Parser::new(&allocator, source, source_type).parse_astro();
        assert!(ret.errors.is_empty(), "Parse errors: {:?}", ret.errors);

        transform(&allocator, source, options, &ret.root)
    }
}
