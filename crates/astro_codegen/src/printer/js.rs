//! Constructors for JavaScript emitted by the Astro runtime transform.
use oxc_allocator::CloneIn;
use oxc_ast::{AstBuilder, NONE, ast::*};
use oxc_ast_visit::VisitMut;
use oxc_span::{GetSpan, SPAN, SourceType, Span};
use oxc_syntax::operator::{BinaryOperator, LogicalOperator};

struct SyntheticSpans(Option<u32>);

impl<'a> VisitMut<'a> for SyntheticSpans {
    fn visit_span(&mut self, span: &mut Span) {
        *span = self.0.map_or(SPAN, |base| Span::empty(base + span.start));
    }
}

#[derive(Clone, Copy)]
pub(super) struct Js<'a>(pub AstBuilder<'a>);

impl<'a> Js<'a> {
    /// Expressions parsed outside the Astro source must not contribute source mappings.
    pub fn parse_synthetic(
        self,
        source: &'a str,
        program: Option<&mut Program<'a>>,
    ) -> Option<Expression<'a>> {
        let mut parsed =
            oxc_parser::Parser::new(self.0.allocator, source, SourceType::ts().with_module(true))
                .parse();
        if !parsed.errors.is_empty() || parsed.program.body.len() != 1 {
            return None;
        }
        let Statement::ExpressionStatement(stmt) = parsed.program.body.pop()? else {
            return None;
        };
        let mut expr = stmt.unbox().expression;
        if expr.span().end as usize != source.len() {
            return None;
        }
        // Oxc reads comments from the program text and attaches them by start offset.
        // Empty spans keep those offsets without mapping option text to the Astro file.
        let base = program
            .filter(|_| !parsed.program.comments.is_empty())
            .map(|program| {
                let base = u32::try_from(program.source_text.len()).unwrap();
                program.source_text = self
                    .0
                    .atom_from_strs_array([program.source_text, source])
                    .as_str();
                for mut comment in parsed.program.comments {
                    comment.span = comment.span.move_right(base);
                    comment.attached_to += base;
                    program.comments.push(comment);
                }
                base
            });
        SyntheticSpans(base).visit_expression(&mut expr);
        Some(expr)
    }

    pub fn id(self, name: &'a str) -> Expression<'a> {
        self.0.expression_identifier(SPAN, name)
    }

    pub fn string(self, value: &str) -> Expression<'a> {
        self.string_at(SPAN, value)
    }

    pub fn string_at(self, span: Span, value: &str) -> Expression<'a> {
        self.0
            .expression_string_literal(span, self.0.atom(value), None)
    }

    pub fn component_reference(self, name: &str) -> Expression<'a> {
        let mut path = self.0.str(name).split('.');
        let mut expr = match path.next().unwrap() {
            "this" => self.0.expression_this(SPAN),
            root => self.id(root),
        };
        for property in path {
            expr = self.member(expr, property).into();
        }
        expr
    }

    pub fn member(self, object: Expression<'a>, name: &'a str) -> MemberExpression<'a> {
        self.0
            .member_expression_static(SPAN, object, self.0.identifier_name(SPAN, name), false)
    }

    pub fn call_at(
        self,
        span: Span,
        name: &'a str,
        args: impl IntoIterator<Item = Expression<'a>>,
    ) -> Expression<'a> {
        // Oxc maps the callee identifier when printing an ordinary call.
        self.invoke(self.0.expression_identifier(span, name), args)
    }

    pub fn call(
        self,
        name: &'a str,
        args: impl IntoIterator<Item = Expression<'a>>,
    ) -> Expression<'a> {
        self.call_at(SPAN, name, args)
    }

    pub fn call_method(
        self,
        object: Expression<'a>,
        method: &'a str,
        args: impl IntoIterator<Item = Expression<'a>>,
    ) -> Expression<'a> {
        self.invoke(self.member(object, method).into(), args)
    }

    pub fn invoke(
        self,
        callee: Expression<'a>,
        args: impl IntoIterator<Item = Expression<'a>>,
    ) -> Expression<'a> {
        self.0.expression_call(
            SPAN,
            callee,
            NONE,
            self.0.vec_from_iter(args.into_iter().map(Argument::from)),
            false,
        )
    }

    pub fn array(self, values: impl IntoIterator<Item = Expression<'a>>) -> Expression<'a> {
        self.0.expression_array(
            SPAN,
            self.0
                .vec_from_iter(values.into_iter().map(ArrayExpressionElement::from)),
        )
    }

    pub fn object(self, props: impl IntoIterator<Item = ObjectPropertyKind<'a>>) -> Expression<'a> {
        self.0.expression_object(SPAN, self.0.vec_from_iter(props))
    }

    pub fn prop(self, span: Span, key: &str, value: Expression<'a>) -> ObjectPropertyKind<'a> {
        let key = self.string_at(span, key);
        self.property(span, key.into(), value, false)
    }

    pub fn field(self, key: &'a str, value: Expression<'a>) -> ObjectPropertyKind<'a> {
        let key = self.0.property_key_static_identifier(SPAN, key);
        self.property(SPAN, key, value, false)
    }

    pub fn property(
        self,
        span: Span,
        key: PropertyKey<'a>,
        value: Expression<'a>,
        computed: bool,
    ) -> ObjectPropertyKind<'a> {
        self.0.object_property_kind_object_property(
            span,
            PropertyKind::Init,
            key,
            value,
            false,
            false,
            computed,
        )
    }

    pub fn arrow_params(self, names: &[&'a str]) -> FormalParameters<'a> {
        let a = self.0;
        let items = a.vec_from_iter(names.iter().map(|&name| {
            a.formal_parameter(
                SPAN,
                a.vec(),
                a.binding_pattern_binding_identifier(SPAN, name),
                NONE,
                NONE,
                false,
                None,
                false,
                false,
            )
        }));
        a.formal_parameters(
            SPAN,
            FormalParameterKind::ArrowFormalParameters,
            items,
            NONE,
        )
    }

    pub fn arrow(self, names: &[&'a str], is_async: bool, value: Expression<'a>) -> Expression<'a> {
        let a = self.0;
        let body = a.function_body(SPAN, a.vec(), a.vec1(a.statement_expression(SPAN, value)));
        a.expression_arrow_function(
            SPAN,
            true,
            is_async,
            NONE,
            self.arrow_params(names),
            NONE,
            body,
        )
    }

    pub fn binding(self, name: &'a str, value: Expression<'a>) -> Declaration<'a> {
        let a = self.0;
        let kind = VariableDeclarationKind::Const;
        let decl = a.variable_declarator(
            SPAN,
            kind,
            a.binding_pattern_binding_identifier(SPAN, name),
            NONE,
            Some(value),
            false,
        );
        a.declaration_variable(SPAN, kind, a.vec1(decl), false)
    }

    pub fn import(
        self,
        path: &str,
        specifiers: Option<oxc_allocator::Vec<'a, ImportDeclarationSpecifier<'a>>>,
        clause: Option<&WithClause<'a>>,
    ) -> Statement<'a> {
        let clause = clause.map(|c| {
            let mut clause = c.clone_in(self.0.allocator);
            SyntheticSpans(None).visit_with_clause(&mut clause);
            self.0.alloc(clause)
        });
        self.0
            .module_declaration_import_declaration(
                SPAN,
                specifiers,
                self.0.string_literal(SPAN, self.0.atom(path), None),
                None,
                clause,
                ImportOrExportKind::Value,
            )
            .into()
    }

    pub fn scoped_class(self, value: Expression<'a>, scope: &str) -> Expression<'a> {
        let value =
            self.0
                .expression_logical(SPAN, value, LogicalOperator::Coalesce, self.string(""));
        self.0.expression_binary(
            SPAN,
            value,
            BinaryOperator::Addition,
            self.string(&format!(" {scope}")),
        )
    }

    pub fn quasi(self, raw: &str, tail: bool) -> TemplateElement<'a> {
        self.0.template_element(
            SPAN,
            TemplateElementValue {
                raw: self.0.atom(raw),
                cooked: None,
            },
            tail,
            false,
        )
    }
}
