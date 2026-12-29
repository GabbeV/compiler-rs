//! Slot analysis and printing.
//!
//! This module handles two concerns:
//!
//! 1. **Slot analysis** — pure functions that inspect JSX children and expressions
//!    to determine which slots they belong to (`SlotValue`, `ExpressionSlotInfo`,
//!    `extract_slots_from_expression`, etc.).
//!
//! 2. **Slot printing** — `impl AstroCodegen` methods that emit the slot objects
//!    passed to `$$renderComponent` (`component_slots`,
//!    `slot_branch`).

use oxc_allocator::TakeIn;
use oxc_ast::ast::*;
use oxc_ast_visit::Visit;
use oxc_span::{ContentEq, GetSpanMut, SPAN, Span};
use oxc_syntax::scope::ScopeFlags;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::{AstroCodegen, AwaitDetector, runtime};
use crate::options::CompactMode;

/// Represents a slot attribute value — either a static string or a dynamic expression.
#[derive(Debug, Clone, Copy)]
enum SlotValue<'a> {
    /// Static slot name like `slot="header"`.
    Static(&'a str),
    /// Dynamic slot name like `slot={name}`.
    Dynamic(&'a Expression<'a>),
}

/// Extract the slot attribute value (static or dynamic) from a JSX element's attributes.
fn get_slot_attribute_value<'a>(attrs: &'a [JSXAttributeItem<'a>]) -> Option<SlotValue<'a>> {
    for attr in attrs {
        if let JSXAttributeItem::Attribute(attr) = attr
            && let JSXAttributeName::Identifier(ident) = &attr.name
            && ident.name.as_str() == "slot"
        {
            match &attr.value {
                Some(JSXAttributeValue::StringLiteral(lit)) => {
                    return Some(SlotValue::Static(lit.value.as_str()));
                }
                Some(JSXAttributeValue::ExpressionContainer(expr)) => {
                    if let Some(e) = expr.expression.as_expression() {
                        return Some(SlotValue::Dynamic(e));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

// Source offsets identify result elements and their async callbacks after the
// expression moves into the output tree. JSX in a test or local binding is input.
type SlotBranches = SmallVec<[u32; 4]>;

#[derive(Default)]
struct SlotAnalysis<'a> {
    names: Vec<SlotValue<'a>>,
    branches: SlotBranches,
    async_slot_callbacks: SmallVec<[u32; 1]>,
}

/// Information about slots found within an expression container.
#[derive(Debug)]
enum ExpressionSlotInfo<'a> {
    /// No slotted elements found — treat as default slot.
    None,
    Single(SlotValue<'a>),
    /// Arrays and callback-local slot names need a runtime collector.
    Mapped(SlotBranches, bool),
    /// Multiple slotted branches determine slot presence at runtime.
    Multiple(SlotBranches),
}

fn extract_slots_from_expression<'a>(
    expr: &'a JSXExpression<'a>,
    has_await: bool,
) -> ExpressionSlotInfo<'a> {
    let Some(inner) = expr.as_expression() else {
        return ExpressionSlotInfo::None;
    };
    let mut slots = SlotAnalysis::default();
    collect_slots_from_expression(inner, &mut slots);
    if slots.names.is_empty() {
        return ExpressionSlotInfo::None;
    }

    // Arrays need merging by slot name. Callback-local keys must be evaluated inside the callback.
    let mapped = matches!(inner.get_inner_expression(), Expression::ArrayExpression(_))
        || dynamic_slot_references_local_binding(inner, &slots.names);

    // A synchronous factory needs the mapped callbacks to return slot objects directly.
    if mapped && !has_await {
        slots.branches.extend(slots.async_slot_callbacks);
    }
    slots.branches.sort_unstable();
    if mapped {
        return ExpressionSlotInfo::Mapped(
            slots.branches,
            has_await && mapped_has_async_callback(inner),
        );
    }

    // Even two branches with the same name must let the runtime decide slot presence.
    match slots.names.as_slice() {
        [slot] => ExpressionSlotInfo::Single(*slot),
        _ => ExpressionSlotInfo::Multiple(slots.branches),
    }
}

fn dynamic_slot_references_local_binding(expr: &Expression<'_>, slots: &[SlotValue<'_>]) -> bool {
    if !slots
        .iter()
        .any(|slot| matches!(slot, SlotValue::Dynamic(_)))
    {
        return false;
    }
    let mut bound = BoundNameCollector::default();
    bound.visit_expression(expr);
    !bound.names.is_empty()
        && slots.iter().any(|slot| match slot {
            SlotValue::Dynamic(expr) => expression_references_any(expr, &bound.names),
            SlotValue::Static(_) => false,
        })
}

fn mapped_has_async_callback(expr: &Expression<'_>) -> bool {
    let mut detector = AsyncCallbackDetector { found: false };
    detector.visit_expression(expr);
    detector.found
}

struct AsyncCallbackDetector {
    found: bool,
}

impl<'a> Visit<'a> for AsyncCallbackDetector {
    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        self.found |= arrow.r#async;
        oxc_ast_visit::walk::walk_arrow_function_expression(self, arrow);
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
        self.found |= func.r#async;
        oxc_ast_visit::walk::walk_function(self, func, flags);
    }
}

/// Collects the names bound by binding patterns (params, destructuring targets).
#[derive(Default)]
struct BoundNameCollector {
    names: FxHashSet<String>,
}

impl<'a> Visit<'a> for BoundNameCollector {
    fn visit_binding_identifier(&mut self, ident: &BindingIdentifier<'a>) {
        self.names.insert(ident.name.to_string());
    }
}

/// Checks whether an expression references any identifier in `names`.
struct ReferenceChecker<'n> {
    names: &'n FxHashSet<String>,
    found: bool,
}

impl<'a> Visit<'a> for ReferenceChecker<'_> {
    fn visit_identifier_reference(&mut self, ident: &IdentifierReference<'a>) {
        if !self.found && self.names.contains(ident.name.as_str()) {
            self.found = true;
        }
    }
}

fn expression_references_any(expr: &Expression<'_>, names: &FxHashSet<String>) -> bool {
    let mut checker = ReferenceChecker {
        names,
        found: false,
    };
    checker.visit_expression(expr);
    checker.found
}

fn collect_slots_from_arrow<'a>(
    arrow: &'a oxc_ast::ast::ArrowFunctionExpression<'a>,
    slots: &mut SlotAnalysis<'a>,
) {
    if arrow.expression {
        if let Some(oxc_ast::ast::Statement::ExpressionStatement(expr_stmt)) =
            arrow.body.statements.first()
        {
            collect_slots_from_expression(&expr_stmt.expression, slots);
        }
    } else {
        collect_slots_from_function_body(&arrow.body, slots);
    }
    if arrow.r#async {
        slots.async_slot_callbacks.push(arrow.span.start);
    }
}

fn collect_slots_from_expression<'a>(expr: &'a Expression<'a>, slots: &mut SlotAnalysis<'a>) {
    match expr {
        Expression::JSXElement(el) => {
            slots.branches.push(el.span.start);
            slots
                .names
                .extend(get_slot_attribute_value(&el.opening_element.attributes));
        }
        // A fragment owns its child slots. Its parent receives the fragment as default content.
        Expression::JSXFragment(_) => {}
        Expression::ConditionalExpression(cond) => {
            collect_slots_from_expression(&cond.consequent, slots);
            collect_slots_from_expression(&cond.alternate, slots);
        }
        Expression::LogicalExpression(logic) => {
            collect_slots_from_expression(&logic.right, slots);
        }
        Expression::ParenthesizedExpression(paren) => {
            collect_slots_from_expression(&paren.expression, slots);
        }
        Expression::ArrowFunctionExpression(arrow) => {
            collect_slots_from_arrow(arrow, slots);
        }
        Expression::CallExpression(call) => {
            collect_slots_from_call(call, slots);
        }
        Expression::ChainExpression(chain) => {
            // e.g. items?.map(item => <div slot="item">{item}</div>)
            // Unwrap the chain to reach the inner CallExpression.
            if let oxc_ast::ast::ChainElement::CallExpression(call) = &chain.expression {
                collect_slots_from_call(call, slots);
            }
        }
        Expression::ArrayExpression(arr) => {
            collect_slots_from_array(arr, slots);
        }
        _ => {}
    }
}

// A JSX argument or receiver can name the slot for the whole call, but the
// call operates on its rendered value.
fn collect_slots_from_call_input<'a>(expr: &'a Expression<'a>, slots: &mut SlotAnalysis<'a>) {
    if let Expression::JSXElement(el) = expr {
        slots
            .names
            .extend(get_slot_attribute_value(&el.opening_element.attributes));
    } else {
        collect_slots_from_expression(expr, slots);
    }
}

/// Collect slots from a call's arguments and its callee receiver, so a `.map(cb)`
/// behind another method (`.map(cb).filter(…)`) is still found.
fn collect_slots_from_call<'a>(call: &'a CallExpression<'a>, slots: &mut SlotAnalysis<'a>) {
    if let Some(member) = call.callee.as_member_expression() {
        // A receiver such as [<Icon />] in [<Icon />].map(...) supplies ordinary
        // JSX unless it produces named slots itself, as in .map(...).filter(...).
        let names = slots.names.len();
        let branches = slots.branches.len();
        let callbacks = slots.async_slot_callbacks.len();
        collect_slots_from_call_input(member.object().without_parentheses(), slots);
        if slots.names.len() == names {
            slots.branches.truncate(branches);
            slots.async_slot_callbacks.truncate(callbacks);
        }
    }
    for arg in &call.arguments {
        let expr = match arg {
            Argument::SpreadElement(spread) => &spread.argument,
            _ => arg.to_expression(),
        }
        .without_parentheses();
        let names = slots.names.len();
        if let Expression::FunctionExpression(func) = expr {
            if let Some(body) = &func.body {
                collect_slots_from_function_body(body, slots);
                if func.r#async {
                    slots.async_slot_callbacks.push(func.span.start);
                }
            }
        } else {
            collect_slots_from_call_input(expr, slots);
        }
        // Slot discovery only considers direct function arguments and ignores
        // spreads. Their branches still need lowering if the call produces slots.
        if matches!(arg, Argument::SpreadElement(_))
            || (matches!(expr, Expression::FunctionExpression(_))
                && !matches!(arg, Argument::FunctionExpression(_)))
        {
            slots.names.truncate(names);
        }
    }
}

fn collect_slots_from_array<'a>(arr: &'a ArrayExpression<'a>, slots: &mut SlotAnalysis<'a>) {
    for element in &arr.elements {
        match element {
            ArrayExpressionElement::SpreadElement(spread) => {
                collect_slots_from_expression(&spread.argument, slots);
            }
            ArrayExpressionElement::Elision(_) => {}
            _ => {
                if let Some(expr) = element.as_expression() {
                    collect_slots_from_expression(expr, slots);
                }
            }
        }
    }
}

/// Collect slot entries from return statements inside a function body.
fn collect_slots_from_function_body<'a>(
    body: &'a oxc_ast::ast::FunctionBody<'a>,
    slots: &mut SlotAnalysis<'a>,
) {
    for stmt in &body.statements {
        collect_slots_from_statement(stmt, slots);
    }
}

/// Recursively collect slot entries from statements (looking into return, switch, if, block).
fn collect_slots_from_statement<'a>(
    stmt: &'a oxc_ast::ast::Statement<'a>,
    slots: &mut SlotAnalysis<'a>,
) {
    use oxc_ast::ast::Statement;
    match stmt {
        Statement::ReturnStatement(ret) => {
            if let Some(arg) = &ret.argument {
                collect_slots_from_expression(arg, slots);
            }
        }
        Statement::SwitchStatement(switch_stmt) => {
            for case in &switch_stmt.cases {
                for s in &case.consequent {
                    collect_slots_from_statement(s, slots);
                }
            }
        }
        Statement::BlockStatement(block) => {
            for s in &block.body {
                collect_slots_from_statement(s, slots);
            }
        }
        Statement::IfStatement(if_stmt) => {
            collect_slots_from_statement(&if_stmt.consequent, slots);
            if let Some(alt) = &if_stmt.alternate {
                collect_slots_from_statement(alt, slots);
            }
        }
        Statement::TryStatement(try_stmt) => {
            for s in &try_stmt.block.body {
                collect_slots_from_statement(s, slots);
            }
            if let Some(handler) = &try_stmt.handler {
                for s in &handler.body.body {
                    collect_slots_from_statement(s, slots);
                }
            }
            if let Some(finalizer) = &try_stmt.finalizer {
                for s in &finalizer.body {
                    collect_slots_from_statement(s, slots);
                }
            }
        }
        Statement::ForStatement(for_stmt) => {
            collect_slots_from_statement(&for_stmt.body, slots);
        }
        Statement::ForInStatement(for_in) => {
            collect_slots_from_statement(&for_in.body, slots);
        }
        Statement::ForOfStatement(for_of) => {
            collect_slots_from_statement(&for_of.body, slots);
        }
        Statement::WhileStatement(while_stmt) => {
            collect_slots_from_statement(&while_stmt.body, slots);
        }
        Statement::DoWhileStatement(do_while) => {
            collect_slots_from_statement(&do_while.body, slots);
        }
        Statement::LabeledStatement(labeled) => {
            collect_slots_from_statement(&labeled.body, slots);
        }
        _ => {}
    }
}

impl<'a> AstroCodegen<'a> {
    /// Check if a JSX child has meaningful content (not just whitespace or empty expressions).
    pub(super) fn jsx_child_has_content(child: &JSXChild<'a>) -> bool {
        match child {
            JSXChild::Text(text) => !text.value.trim().is_empty(),
            JSXChild::ExpressionContainer(expr) => {
                !matches!(expr.expression, JSXExpression::EmptyExpression(_))
            }
            JSXChild::Element(_)
            | JSXChild::Fragment(_)
            | JSXChild::Spread(_)
            | JSXChild::AstroComment(_) => true,
            JSXChild::AstroScript(_) | JSXChild::AstroDoctype(_) => false,
        }
    }

    fn print_slot_children(&mut self, children: &mut [&mut JSXChild<'a>]) {
        if self.options.compact == CompactMode::Disabled {
            for child in children {
                self.print_jsx_child(child);
            }
        } else {
            self.print_jsx_children_compact_refs(children, true);
        }
    }

    /// Print all children as a single default slot, preserving slot attributes.
    /// Used for custom elements (web components) where the browser handles slots.
    pub(super) fn default_slot(&mut self, children: &mut [JSXChild<'a>]) -> Expression<'a> {
        let is_async = AwaitDetector::found_in_children(children);
        let mut rendered: Vec<_> = children
            .iter_mut()
            .filter(|child| {
                !(self.options.strip_slot_comments && matches!(child, JSXChild::AstroComment(_)))
            })
            .collect();

        let body = self.render(|s| s.print_slot_children(&mut rendered));
        self.js
            .object([self.js.prop(SPAN, "default", self.slot(body, is_async))])
    }

    pub(super) fn component_slots(&mut self, children: &mut [JSXChild<'a>]) -> Expression<'a> {
        let js = self.js;
        let mut default_children = Vec::new();
        // Direct and expression-wrapped siblings with the same slot name share one property.
        let mut named_slots: Vec<(Expression<'a>, Vec<&mut JSXChild<'a>>)> = Vec::new();
        let mut dynamic_slots = Vec::new();
        let mut conditional_slots = Vec::new();
        let mut mapped_dynamic_slots = Vec::new();

        let mut children = children.iter_mut().enumerate().peekable();
        let mut previous_is_expr = false;
        while let Some((i, child)) = children.next() {
            let prev_is_expr = std::mem::replace(
                &mut previous_is_expr,
                matches!(child, JSXChild::ExpressionContainer(_)),
            );
            // Skip HTML comments in slots if configured
            if self.options.strip_slot_comments && matches!(child, JSXChild::AstroComment(_)) {
                continue;
            }

            let slot = match child {
                JSXChild::Element(el) => get_slot_attribute_value(&el.opening_element.attributes),
                JSXChild::ExpressionContainer(expr) => {
                    match extract_slots_from_expression(
                        &expr.expression,
                        self.scan_result.has_await,
                    ) {
                        ExpressionSlotInfo::None => None,
                        ExpressionSlotInfo::Single(slot) => Some(slot),
                        ExpressionSlotInfo::Mapped(branches, is_async) => {
                            mapped_dynamic_slots.push((
                                expr.span,
                                expr.expression.take_in(self.allocator),
                                branches,
                                is_async,
                            ));
                            continue;
                        }
                        ExpressionSlotInfo::Multiple(branches) => {
                            conditional_slots
                                .push((expr.expression.take_in(self.allocator), branches));
                            continue;
                        }
                    }
                }
                JSXChild::Text(text) => {
                    // Match the Go compiler's filtering of whitespace beside slot expressions.
                    if text.value.trim().is_empty() {
                        let next_is_expr =
                            matches!(children.peek(), Some((_, JSXChild::ExpressionContainer(_))));
                        if prev_is_expr || (i == 0 && next_is_expr) {
                            continue;
                        }
                    }
                    None
                }
                _ => None,
            };
            match slot {
                Some(SlotValue::Static(name)) => {
                    let name = self.component_string(SPAN, name);
                    if let Some((_, group)) = named_slots
                        .iter_mut()
                        .find(|(key, _)| key.content_eq(&name))
                    {
                        group.push(child);
                    } else {
                        named_slots.push((name, vec![child]));
                    }
                }
                Some(SlotValue::Dynamic(expr)) => dynamic_slots.push((self.lower(expr), child)),
                None => default_children.push(child),
            }
        }

        let mut props = vec![];
        if default_children
            .iter()
            .any(|c| Self::jsx_child_has_content(c))
        {
            let is_async = AwaitDetector::found_in_refs(&default_children);
            let body = self.render(|s| s.print_slot_children(&mut default_children));
            props.push(js.prop(SPAN, "default", self.slot(body, is_async)));
        }
        let prev = std::mem::replace(&mut self.skip_slot_attribute, true);
        for (name, mut children) in named_slots {
            let is_async = AwaitDetector::found_in_refs(&children);
            let body = self.render(|s| s.print_slot_children(&mut children));
            props.push(js.property(SPAN, name.into(), self.slot(body, is_async), false));
        }
        // Direct slots get the head instruction before a conditional branch can claim it.
        dynamic_slots.sort_by_key(|(_, child)| matches!(child, JSXChild::ExpressionContainer(_)));
        for (key, child) in dynamic_slots {
            let is_async = AwaitDetector::found_in_child(child);
            let body = self.render(|s| s.print_slot_children(&mut [child]));
            props.push(js.property(SPAN, key.into(), self.slot(body, is_async), true));
        }
        self.skip_slot_attribute = prev;
        let object = js.object(props);
        if conditional_slots.is_empty() && mapped_dynamic_slots.is_empty() {
            return object;
        }
        let mut args = vec![object];
        for (expr, branches) in conditional_slots {
            args.push(self.lower_expression(expr.into_expression(), &branches));
        }
        for (span, expr, branches, is_async) in mapped_dynamic_slots {
            self.skip_slot_attribute = true;
            let value = self.lower_expression(expr.into_expression(), &branches);
            self.skip_slot_attribute = prev;
            args.push(self.collect_slots(span, value, is_async));
        }
        js.call(runtime::MERGE_SLOTS, args)
    }

    pub(super) fn slot_branch(&mut self, el: &mut JSXElement<'a>) -> Expression<'a> {
        let js = self.js;
        let key = get_slot_attribute_value(&el.opening_element.attributes);
        let prev = self.skip_slot_attribute;
        self.skip_slot_attribute |= key.is_some();
        let span = el.opening_element.span;
        let (key, computed) = match key {
            Some(SlotValue::Dynamic(expr)) => (self.lower(expr), true),
            Some(SlotValue::Static(name)) => (self.component_string(span, name), false),
            None => (js.string_at(span, "default"), false),
        };
        let is_async = AwaitDetector::found_in_element(el);
        let body = self.render(|s| s.print_jsx_element(el));
        self.skip_slot_attribute = prev;
        let slot = self.slot(body, is_async);
        js.object([js.property(span, key.into(), slot, computed)])
    }

    // Mapped slots may yield nested arrays or promises. Resolve them before merging the slot objects.
    fn collect_slots(&self, span: Span, value: Expression<'a>, is_async: bool) -> Expression<'a> {
        let source = if is_async {
            r#"(async function $$collectSlots($$v) {
                $$v = await $$v;
                return Array.isArray($$v)
                    ? Object.assign({}, ...await Promise.all($$v.map($$collectSlots)))
                    : $$v && typeof $$v === "object" ? $$v : {};
            })"#
        } else {
            r#"(function $$collectSlots($$v) {
                return Array.isArray($$v)
                    ? $$v.reduce((a, x) => Object.assign(a, $$collectSlots(x)), {})
                    : $$v && typeof $$v === "object" ? $$v : {};
            })"#
        };
        let mut collector = self
            .js
            .parse_synthetic(source, None)
            .expect("valid slot collector");
        *collector.without_parentheses_mut().span_mut() = span;
        let call = self.js.invoke(collector, [value]);
        if is_async {
            self.js.0.expression_await(span, call)
        } else {
            call
        }
    }
}
