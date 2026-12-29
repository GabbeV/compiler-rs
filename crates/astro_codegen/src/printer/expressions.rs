//! Lower JSX inside ordinary JavaScript, leaving the enclosing expression tree to Oxc.
use oxc_allocator::{CloneIn, TakeIn};
use oxc_ast::{NONE, ast::*};
use oxc_ast_visit::{VisitMut, walk_mut};
use oxc_span::{SPAN, Span};

use super::{AstroCodegen, AwaitDetector, runtime};

#[derive(Default)]
pub(super) struct Template<'a> {
    text: String,
    quasis: Vec<TemplateElement<'a>>,
    expressions: Vec<Expression<'a>>,
}

impl<'a> AstroCodegen<'a> {
    pub(super) fn print(&mut self, text: &str) {
        // Match the JavaScript lexer's line ending normalization for template literals.
        if text.contains('\r') {
            self.template
                .text
                .push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
        } else {
            self.template.text.push_str(text);
        }
    }

    pub(super) fn print_parts<const N: usize>(&mut self, parts: [&str; N]) {
        for part in parts {
            self.print(part);
        }
    }

    fn flush_quasi(&mut self, tail: bool) {
        let t = &mut self.template;
        t.quasis.push(self.js.quasi(&t.text, tail));
        t.text.clear();
    }

    pub(super) fn interpolate(&mut self, expr: Expression<'a>) {
        self.flush_quasi(false);
        self.template.expressions.push(expr);
    }

    pub(super) fn render(&mut self, children: impl FnOnce(&mut Self)) -> Expression<'a> {
        let parent = std::mem::take(&mut self.template);
        children(self);
        self.flush_quasi(true);
        let t = std::mem::replace(&mut self.template, parent);
        let a = self.js.0;
        let literal = a.template_literal(
            SPAN,
            a.vec_from_iter(t.quasis),
            a.vec_from_iter(t.expressions),
        );
        a.expression_tagged_template(SPAN, self.js.id(runtime::RENDER), NONE, literal)
    }

    pub(super) fn slot(&self, value: Expression<'a>, is_async: bool) -> Expression<'a> {
        let params: &[&str] = if self.options.result_scoped_slot {
            &[runtime::RESULT]
        } else {
            &[]
        };
        self.js.arrow(params, is_async, value)
    }

    pub(super) fn print_jsx_fragment(&mut self, frag: &mut JSXFragment<'a>) {
        let js = self.js;
        let is_async = AwaitDetector::found_in_children(&frag.children);
        let body = self.render(|s| s.print_jsx_children_compact(&mut frag.children));
        let slot = self.slot(body, is_async);
        self.interpolate(js.call_at(
            frag.opening_fragment.span,
            runtime::RENDER_COMPONENT,
            [
                js.id(runtime::RESULT),
                js.string("Fragment"),
                js.id(runtime::FRAGMENT),
                js.object([]),
                js.object([js.prop(SPAN, "default", slot)]),
            ],
        ));
    }

    pub(super) fn print_jsx_expression_container(&mut self, expr: &mut JSXExpressionContainer<'a>) {
        if let JSXExpression::EmptyExpression(empty) = &expr.expression
            && !empty.span.source_text(self.source_text).trim().is_empty()
        {
            return;
        }
        let value = self.take_jsx_value(&mut expr.expression);
        self.interpolate(value);
    }

    pub(super) fn print_jsx_spread_child(&mut self, spread: &mut JSXSpreadChild<'a>) {
        let value = self.lower_expression(spread.expression.take_in(self.allocator), &[]);
        self.interpolate(value);
    }

    pub(super) fn take_jsx_value(&mut self, expr: &mut JSXExpression<'a>) -> Expression<'a> {
        match expr.as_expression_mut() {
            Some(e) => self.lower_expression(e.take_in(self.allocator), &[]),
            None => self.js.0.void_0(SPAN),
        }
    }

    pub(super) fn jsx_value(&mut self, expr: &JSXExpression<'a>) -> Expression<'a> {
        match expr.as_expression() {
            Some(expr) => self.lower(expr),
            None => self.js.0.void_0(SPAN),
        }
    }

    pub(super) fn lower(&mut self, expr: &Expression<'_>) -> Expression<'a> {
        self.lower_expression(expr.clone_in(self.allocator), &[])
    }

    pub(super) fn lower_expression(
        &mut self,
        mut expr: Expression<'a>,
        slot_branches: &[u32],
    ) -> Expression<'a> {
        let saved = std::mem::replace(&mut self.in_expression, true);
        LowerJsx {
            printer: self,
            slot_branches,
        }
        .visit_expression(&mut expr);
        self.in_expression = saved;
        expr
    }
}

struct LowerJsx<'p, 'a> {
    printer: &'p mut AstroCodegen<'a>,
    slot_branches: &'p [u32],
}

impl<'a> VisitMut<'a> for LowerJsx<'_, 'a> {
    fn visit_expression(&mut self, expr: &mut Expression<'a>) {
        let p = &mut self.printer;
        let is_slot_branch = |span: Span| self.slot_branches.binary_search(&span.start).is_ok();
        match expr {
            Expression::JSXElement(el) => {
                *expr = if is_slot_branch(el.span) {
                    p.slot_branch(el)
                } else {
                    p.render(|s| s.print_jsx_element(el))
                };
            }
            Expression::JSXFragment(frag) => {
                *expr = p.render(|s| {
                    if frag.opening_fragment.span.is_empty() {
                        s.print_jsx_children_compact(&mut frag.children);
                    } else {
                        s.print_jsx_fragment(frag);
                    }
                });
            }
            _ => {
                match expr {
                    Expression::ArrowFunctionExpression(f)
                        if f.r#async && is_slot_branch(f.span) =>
                    {
                        f.r#async = false
                    }
                    Expression::FunctionExpression(f) if f.r#async && is_slot_branch(f.span) => {
                        f.r#async = false
                    }
                    _ => {}
                }
                walk_mut::walk_expression(self, expr);
            }
        }
    }
}
