//! Assemble the JavaScript module before scope analysis so references from the
//! template participate in TypeScript import elision.
use oxc_allocator::CloneIn;
use oxc_ast::{NONE, ast::*};
use oxc_span::{SPAN, SourceType};
use oxc_syntax::operator::AssignmentOperator;
use rustc_hash::FxHashSet;

use super::{
    AstroCodegen, HoistedScriptType, escape_template_literal, get_component_name, runtime::*,
};

impl<'a> AstroCodegen<'a> {
    pub(super) fn program(&mut self, root: &'a AstroRoot<'a>) -> Program<'a> {
        let js = self.js;
        let a = js.0;
        self.prescan_styles(&root.body);
        let mut body = a.vec();
        let mut helpers = a.vec();
        for local in [
            FRAGMENT,
            RENDER,
            CREATE_ASTRO,
            CREATE_COMPONENT,
            RENDER_COMPONENT,
            RENDER_HEAD,
            MAYBE_RENDER_HEAD,
            UNESCAPE_HTML,
            RENDER_SLOT,
            MERGE_SLOTS,
            ADD_ATTRIBUTE,
            SPREAD_ATTRIBUTES,
            DEFINE_STYLE_VARS,
            DEFINE_SCRIPT_VARS,
            RENDER_TRANSITION,
            CREATE_TRANSITION_SCOPE,
            RENDER_SCRIPT,
            TEMPLATE_ENTER,
            TEMPLATE_EXIT,
            CREATE_METADATA,
        ] {
            if local == CREATE_METADATA && self.options.has_resolve_path() {
                continue;
            }
            if matches!(local, TEMPLATE_ENTER | TEMPLATE_EXIT)
                && !self.scan_result.has_template_element
            {
                continue;
            }
            let name = local.trim_start_matches('$');
            helpers.push(a.import_declaration_specifier_import_specifier(
                SPAN,
                a.module_export_name_identifier_name(SPAN, name),
                a.binding_identifier(SPAN, local),
                ImportOrExportKind::Value,
            ));
        }
        body.push(js.import(self.options.get_internal_url(), Some(helpers), None));
        if self.scan_result.uses_transitions {
            body.push(
                js.import(
                    self.options
                        .transitions_animation_url
                        .as_deref()
                        .unwrap_or("transitions.css"),
                    None,
                    None,
                ),
            );
        }
        let (imports, exports, statements) = self.split_frontmatter(root.frontmatter.as_deref());
        body.extend(imports.into_iter().map(|s| s.clone_in(self.allocator)));
        if !self.options.inline_component_assets {
            let filename = self.options.filename.as_deref().unwrap_or("<stdin>");
            for i in 0..self.extracted_css.len() {
                body.push(js.import(
                    &format!("{filename}?astro&type=style&index={i}&lang.css"),
                    None,
                    None,
                ));
            }
        }
        if !self.options.has_resolve_path() {
            for m in &self.module_imports {
                let spec = a.import_declaration_specifier_import_namespace_specifier(
                    SPAN,
                    a.binding_identifier(SPAN, m.namespace_var),
                );
                body.push(js.import(&m.specifier, Some(a.vec1(spec)), m.assertion));
            }
            body.push(self.metadata());
        }
        let mut program = a.program(
            root.span,
            SourceType::ts().with_module(true),
            self.source_text,
            root.frontmatter.as_ref().map_or_else(
                || a.vec(),
                |fm| fm.program.comments.clone_in(self.allocator),
            ),
            None,
            a.vec(),
            body,
        );
        if self.scan_result.uses_astro_global {
            let call = self.create_astro(&mut program);
            program.body.push(js.binding("$$Astro", call).into());
            program
                .body
                .push(js.binding("Astro", js.id("$$Astro")).into());
        }
        program
            .body
            .extend(exports.into_iter().map(|s| s.clone_in(self.allocator)));
        let name = a.str(&get_component_name(self.options.filename.as_deref()));
        let mut component = a.vec();
        if self.scan_result.uses_astro_global {
            let init = js.call_method(
                js.id("$$result"),
                "createAstro",
                [js.id("$$props"), js.id("$$slots")],
            );
            component.push(js.binding("Astro", init).into());
            let left = js.member(js.id("Astro"), "self");
            component.push(a.statement_expression(
                SPAN,
                a.expression_assignment(SPAN, AssignmentOperator::Assign, left.into(), js.id(name)),
            ));
        }
        component.extend(statements.into_iter().map(|s| s.clone_in(self.allocator)));
        let rendered = self.render(|s| {
            if s.options.inline_component_assets {
                s.print_inline_component_styles();
            }
            if s.needs_maybe_render_head_at_start(&root.body) {
                s.interpolate(js.call(MAYBE_RENDER_HEAD, [js.id(RESULT)]));
                s.render_head_inserted = true;
            }
            // The public API borrows the tree. Clone once so we can move expressions into the output.
            s.print_jsx_body_children(&mut root.body.clone_in(s.allocator));
            if s.options.inline_component_assets {
                for i in 0..s.script_spans.len() {
                    s.render_script(i);
                }
            }
        });
        if !self.define_vars_values.is_empty() {
            let span = match self.define_vars_values.as_slice() {
                [(span, _)] => *span,
                _ => SPAN,
            };
            let vars = js.array(self.define_vars_values.drain(..).map(|(_, value)| value));
            component.push(
                js.binding("$$definedVars", js.call_at(span, DEFINE_STYLE_VARS, [vars]))
                    .into(),
            );
        }
        component.push(a.statement_return(SPAN, Some(rendered)));
        let params = js.arrow_params(&[RESULT, "$$props", "$$slots"]);
        let factory = a.expression_arrow_function(
            SPAN,
            false,
            self.scan_result.has_await,
            NONE,
            params,
            NONE,
            a.function_body(SPAN, a.vec(), component),
        );
        let filename = self
            .options
            .filename
            .as_deref()
            .map_or_else(|| js.id("undefined"), |f| js.string(f));
        let propagation = if self.scan_result.uses_transitions
            || !self.scan_result.server_deferred_components.is_empty()
        {
            js.string("self")
        } else {
            js.id("undefined")
        };
        program.body.push(
            js.binding(
                name,
                js.call(CREATE_COMPONENT, [factory, filename, propagation]),
            )
            .into(),
        );
        program.body.push(
            a.module_declaration_export_default_declaration(SPAN, js.id(name).into())
                .into(),
        );
        program
    }

    pub(super) fn render_script(&mut self, index: usize) {
        let js = self.js;
        let filename = self
            .options
            .filename
            .as_deref()
            .unwrap_or("/src/pages/index.astro");
        self.interpolate(js.call_at(
            self.script_spans[index],
            RENDER_SCRIPT,
            [
                js.id(RESULT),
                js.string(&format!(
                    "{filename}?astro&type=script&index={index}&lang.ts"
                )),
            ],
        ));
    }

    fn create_astro(&mut self, program: &mut Program<'a>) -> Expression<'a> {
        let js = self.js;
        // The API accepts a separate JavaScript argument list with its own source coordinates.
        if let Some(args) = self.options.astro_global_args.as_deref() {
            let text = js.0.str(&format!("{CREATE_ASTRO}({args})"));
            if let Some(Expression::CallExpression(call)) = js.parse_synthetic(text, Some(program))
                && call.callee.is_specific_id(CREATE_ASTRO)
            {
                return Expression::CallExpression(call);
            }
            self.diagnostics.push(crate::Diagnostic {
                severity: crate::DiagnosticSeverity::Error,
                text: "Invalid JavaScript argument list in astroGlobalArgs".into(),
                hint: String::new(),
                labels: Vec::new(),
            });
        }
        js.call(CREATE_ASTRO, [js.string("https://astro.build")])
    }

    fn metadata(&self) -> Statement<'a> {
        let js = self.js;
        let a = js.0;
        let scan = &self.scan_result;
        let modules = js.array(self.module_imports.iter().map(|m| {
            let entries = m
                .assertion
                .iter()
                .flat_map(|c| c.with_entries.iter())
                .map(|attr| {
                    let value = js.string(attr.value.value.as_str());
                    match &attr.key {
                        ImportAttributeKey::Identifier(id) => js.field(id.name.as_str(), value),
                        ImportAttributeKey::StringLiteral(lit) => {
                            js.prop(SPAN, lit.value.as_str(), value)
                        }
                    }
                });
            js.object([
                js.field("module", js.id(m.namespace_var)),
                js.field("specifier", js.string(&m.specifier)),
                js.field("assert", js.object(entries)),
            ])
        }));
        let hydrated = &scan.hydrated_components;
        let custom = hydrated
            .iter()
            .filter(|c| c.is_custom_element)
            .map(|c| js.string(&c.name));
        let regular = hydrated
            .iter()
            .rev()
            .filter(|c| !c.is_custom_element)
            .map(|c| js.component_reference(&c.name));
        let mut seen = FxHashSet::default();
        let client = js.array(scan.client_only_components.iter().filter_map(|h| {
            let root = h.name.split('.').next()?;
            let specifier = &self.component_imports.get(root)?.specifier;
            seen.insert(specifier).then(|| js.string(specifier))
        }));
        let directives = js.array(scan.hydration_directives.iter().map(|d| js.string(d)));
        let set = a.expression_new(SPAN, js.id("Set"), NONE, a.vec1(directives.into()));
        let hoisted = js.array(scan.hoisted_scripts.iter().map(
            |script| match script.script_type {
                HoistedScriptType::Inline => {
                    let raw = escape_template_literal(script.code.as_deref().unwrap_or(""));
                    let value =
                        a.expression_template_literal(SPAN, a.vec1(js.quasi(&raw, true)), a.vec());
                    js.object([
                        js.field("type", js.string("inline")),
                        js.field("value", value),
                    ])
                }
                HoistedScriptType::External => js.object([
                    js.field("type", js.string("external")),
                    js.field("src", js.string(script.src.as_deref().unwrap_or(""))),
                ]),
            },
        ));
        let url = self.options.filename.as_deref().map_or_else(
            || {
                let meta = a.expression_meta_property(
                    SPAN,
                    a.identifier_name(SPAN, "import"),
                    a.identifier_name(SPAN, "meta"),
                );
                js.member(meta, "url").into()
            },
            |f| js.string(f),
        );
        let options = js.object([
            js.field("modules", modules),
            js.field("hydratedComponents", js.array(custom.chain(regular))),
            js.field("clientOnlyComponents", client),
            js.field("hydrationDirectives", set),
            js.field("hoisted", hoisted),
        ]);
        let decl = js.binding("$$metadata", js.call(CREATE_METADATA, [url, options]));
        a.module_declaration_export_named_declaration(
            SPAN,
            Some(decl),
            a.vec(),
            None,
            ImportOrExportKind::Value,
            NONE,
        )
        .into()
    }
}
