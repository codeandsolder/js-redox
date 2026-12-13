//! Lexical function identity, receiver semantics and positional argument recovery.
//!
//! A callable fact describes a value, not execution. Immutable aliases preserve
//! object identity; binding creates a new function object. Prefix arguments are
//! captured at the bind expression, and unknown spreads never shift a later
//! argument into a falsely proven position.
use super::{
    ApiBindingWitness, BTreeSet, BindingPattern, CallExpression, Expression, FetchInitMethod,
    GetSpan, MutationPath, Program, ProvenConstantEnvironment, ReferenceId, Scoping, Span,
    StaticPrimitiveValue, SymbolId, VariableDeclarator, Visit, allowed_fetch_path,
    allowed_send_beacon_path, allowed_websocket_path, allowed_xhr_path, exact_property_key_utf8,
    fetch_init_method, global_path, literal_method_evidence, method_from_init,
    method_value_evidence, owned_source_text, parenthesized_expression_symbol,
    parenthesized_reference_id, static_string, symbol_has_no_reference_writes, walk,
};
use oxc_ast::ast::{
    Argument, ArrayExpression, ArrayExpressionElement, VariableDeclaration, VariableDeclarationKind,
};
use std::{collections::BTreeMap, rc::Rc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ApiKind {
    Fetch,
    Beacon,
    WebSocket,
    XhrConstructor,
    XhrOpen,
}

impl ApiKind {
    fn from_global(path: &str) -> Option<Self> {
        if allowed_fetch_path(path) {
            Some(Self::Fetch)
        } else if allowed_send_beacon_path(path) {
            Some(Self::Beacon)
        } else if allowed_websocket_path(path) {
            Some(Self::WebSocket)
        } else if allowed_xhr_path(path) {
            Some(Self::XhrConstructor)
        } else {
            None
        }
    }

    pub(super) const fn family(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Beacon => "send_beacon",
            Self::WebSocket => "websocket",
            Self::XhrConstructor => "xhr",
            Self::XhrOpen => "xhr_open_method",
        }
    }

    pub(super) const fn canonical_path(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Beacon => "navigator.sendBeacon",
            Self::WebSocket => "WebSocket",
            Self::XhrConstructor => "XMLHttpRequest",
            Self::XhrOpen => "XMLHttpRequest.prototype.open",
        }
    }

    const fn is_constructor(self) -> bool {
        matches!(self, Self::WebSocket | Self::XhrConstructor)
    }

    const fn needs_receiver(self) -> bool {
        matches!(self, Self::Beacon | Self::XhrOpen)
    }

    pub(super) const fn callsite_kind(self, candidate: bool) -> &'static str {
        match (self, candidate) {
            (Self::Fetch, false) => "fetch",
            (Self::Fetch, true) => "fetch_candidate",
            (Self::Beacon, false) => "send_beacon",
            (Self::Beacon, true) => "send_beacon_candidate",
            (Self::WebSocket, false) => "websocket",
            (Self::WebSocket, true) => "websocket_candidate",
            (Self::XhrOpen, false) => "xhr_open",
            (Self::XhrOpen, true) => "xhr_open_candidate",
            (Self::XhrConstructor, _) => "xhr_constructor",
        }
    }
}

/// A captured argument can include a privately constructed array whose
/// elements originate in different forwarding frames. Preserve that value
/// rather than substituting source text or evaluating JavaScript.
#[derive(Clone, Debug)]
pub(super) enum ForwardedValue<'e, 'a> {
    Expression(&'e Expression<'a>),
    /// Computed primitive captured in its actual invocation environment.
    Primitive {
        value: Rc<StaticPrimitiveValue>,
        span: Span,
    },
    Array {
        span: Span,
        positions: Rc<PositionalArguments<'e, 'a>>,
    },
    Object {
        span: Span,
        fields: Rc<BTreeMap<String, Self>>,
    },
    Unknown(Option<Span>),
    Missing,
}

impl<'e, 'a> ForwardedValue<'e, 'a> {
    pub(super) const fn expression(&self) -> Option<&'e Expression<'a>> {
        match self {
            Self::Expression(expression) => Some(expression),
            _ => None,
        }
    }
    /// Primitive facts are captured once in their originating frame.
    /// An unresolved expression must never be re-evaluated with another
    /// invocation's lexical bindings.
    pub(super) fn primitive(&self) -> Option<&StaticPrimitiveValue> {
        match self {
            Self::Primitive { value, .. } => Some(value.as_ref()),
            Self::Missing => Some(&StaticPrimitiveValue::Undefined),
            _ => None,
        }
    }

    fn init_method(
        &self,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> FetchInitMethod {
        match self {
            Self::Primitive { value, span } => match value.as_ref() {
                StaticPrimitiveValue::String(literal) => literal
                    .as_utf8()
                    .map_or(FetchInitMethod::Unknown, |literal| {
                        literal_method_evidence(source, literal, *span)
                    }),
                _ => FetchInitMethod::Unknown,
            },
            Self::Expression(expr) => method_value_evidence(source, expr, scoping, constants),
            _ => FetchInitMethod::Unknown,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct PositionalArguments<'e, 'a> {
    pub(super) values: Vec<ForwardedValue<'e, 'a>>,
    pub(super) unknown_tail: Option<Span>,
}

impl<'e, 'a> PositionalArguments<'e, 'a> {
    fn from_syntax(args: &'e [Argument<'a>], limit: usize) -> Self {
        let mut positions = Self::default();
        for arg in args.iter().take(limit) {
            if let Some(expr) = arg.as_expression() {
                positions.values.push(ForwardedValue::Expression(expr));
            } else {
                positions.unknown_tail = Some(arg.span());
                break;
            }
        }
        positions
    }

    pub(super) fn value(&self, index: usize) -> ForwardedValue<'e, 'a> {
        self.values.get(index).cloned().unwrap_or_else(|| {
            self.unknown_tail.map_or(ForwardedValue::Missing, |span| {
                ForwardedValue::Unknown(Some(span))
            })
        })
    }
}

enum ArraySource<'e, 'a> {
    Empty,
    Literal(&'e ArrayExpression<'a>),
    Forwarded(Rc<PositionalArguments<'e, 'a>>),
    Unknown(Span),
}

/// Classify `CreateListFromArrayLike` inputs for both ordinary and forwarded
/// dispatch. Only Function.prototype.apply treats null/undefined as empty.
fn apply_array_source<'e, 'a>(
    value: ForwardedValue<'e, 'a>,
    mode: DispatchMode,
    scoping: &Scoping,
    constants: &ProvenConstantEnvironment,
    fallback: Span,
) -> Option<ArraySource<'e, 'a>> {
    match value {
        ForwardedValue::Missing => (!mode.reflect()).then_some(ArraySource::Empty),
        ForwardedValue::Primitive { value, .. } => (!mode.reflect()
            && matches!(
                value.as_ref(),
                StaticPrimitiveValue::Null | StaticPrimitiveValue::Undefined
            ))
        .then_some(ArraySource::Empty),
        ForwardedValue::Array { positions, .. } => Some(ArraySource::Forwarded(positions)),
        ForwardedValue::Object { span, .. } => Some(ArraySource::Unknown(span)),
        ForwardedValue::Unknown(span) => Some(ArraySource::Unknown(span.unwrap_or(fallback))),
        ForwardedValue::Expression(expr) => {
            let expr = expr.without_parentheses();
            if matches!(expr, Expression::NullLiteral(_))
                || global_path(scoping, constants, expr).as_deref() == Some("undefined")
            {
                return (!mode.reflect()).then_some(ArraySource::Empty);
            }
            if matches!(
                expr,
                Expression::StringLiteral(_)
                    | Expression::NumericLiteral(_)
                    | Expression::BooleanLiteral(_)
                    | Expression::BigIntLiteral(_)
            ) || static_string(expr, scoping, constants).is_some()
            {
                return None;
            }
            match expr {
                Expression::ArrayExpression(array) => Some(ArraySource::Literal(array)),
                _ => Some(ArraySource::Unknown(expr.span())),
            }
        }
    }
}

#[derive(Clone, Debug)]
struct ArgumentEvidence {
    string: Option<String>,
    expression: Option<String>,
    init: FetchInitMethod,
}

/// Only the first two positional arguments can affect the supported APIs.
/// An unknown-length spread terminates the exact positional prefix.
#[derive(Clone, Debug, Default)]
pub(super) struct ApiArguments {
    prefix: Vec<Rc<ArgumentEvidence>>,
    unknown_tail: Option<Rc<str>>,
}

impl ApiArguments {
    pub(super) fn append(
        &mut self,
        args: &[Argument<'_>],
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) {
        let args = &args[..args.len().min(2usize.saturating_sub(self.prefix.len()))];
        let first_spread = args
            .iter()
            .position(|arg| matches!(arg, Argument::SpreadElement(_)));
        let values = args
            .iter()
            .take(first_spread.unwrap_or(args.len()))
            .filter_map(Argument::as_expression)
            .map(ForwardedValue::Expression);
        self.append_forwarded(
            values,
            first_spread.map(|index| args[index].span()),
            source,
            scoping,
            constants,
        );
    }

    pub(super) fn append_forwarded<'e, 'a: 'e>(
        &mut self,
        values: impl IntoIterator<Item = ForwardedValue<'e, 'a>>,
        unknown_tail: Option<Span>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) {
        for value in values {
            if self.complete() {
                return;
            }
            match value {
                ForwardedValue::Expression(expr) => {
                    self.push_expression(expr, source, scoping, constants);
                }
                ForwardedValue::Primitive { value, span } => {
                    self.prefix.push(Rc::new(ArgumentEvidence {
                        string: match value.as_ref() {
                            StaticPrimitiveValue::String(text) => text.as_utf8().map(str::to_owned),
                            _ => None,
                        },
                        expression: Some(owned_source_text(source, span)),
                        init: FetchInitMethod::Unknown,
                    }));
                }
                ForwardedValue::Array { span, .. } => self.prefix.push(Rc::new(ArgumentEvidence {
                    string: None,
                    expression: Some(owned_source_text(source, span)),
                    init: FetchInitMethod::Unknown,
                })),
                ForwardedValue::Object { span, fields } => {
                    self.prefix.push(Rc::new(ArgumentEvidence {
                        string: None,
                        expression: Some(owned_source_text(source, span)),
                        init: fields
                            .get("method")
                            .map_or(FetchInitMethod::NoOwnMethod, |value| {
                                value.init_method(source, scoping, constants)
                            }),
                    }));
                }
                ForwardedValue::Unknown(span) => self.prefix.push(Rc::new(ArgumentEvidence {
                    string: None,
                    expression: span.map(|span| owned_source_text(source, span)),
                    init: FetchInitMethod::Unknown,
                })),
                ForwardedValue::Missing => self.prefix.push(Rc::new(ArgumentEvidence {
                    string: None,
                    expression: None,
                    init: FetchInitMethod::Missing,
                })),
            }
        }
        if !self.complete() {
            self.unknown_tail = unknown_tail.map(|span| Rc::from(owned_source_text(source, span)));
        }
    }

    const fn complete(&self) -> bool {
        self.prefix.len() >= 2 || self.unknown_tail.is_some()
    }

    fn push_expression(
        &mut self,
        expr: &Expression<'_>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) {
        self.prefix.push(Rc::new(ArgumentEvidence {
            string: static_string(expr, scoping, constants),
            expression: Some(owned_source_text(source, expr.span())),
            init: fetch_init_method(source, expr, scoping, constants),
        }));
    }

    fn append_array_source(
        &mut self,
        array: ArraySource<'_, '_>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) {
        match array {
            ArraySource::Empty => {}
            ArraySource::Literal(array) => {
                for element in &array.elements {
                    if self.complete() {
                        break;
                    }
                    match element {
                        ArrayExpressionElement::Elision(_) => {
                            self.prefix.push(Rc::new(ArgumentEvidence {
                                string: None,
                                expression: None,
                                init: FetchInitMethod::Unknown,
                            }));
                        }
                        ArrayExpressionElement::SpreadElement(_) => {
                            self.unknown_tail =
                                Some(Rc::from(owned_source_text(source, element.span())));
                        }
                        _ => {
                            if let Some(expr) = element.as_expression() {
                                self.push_expression(expr, source, scoping, constants);
                            }
                        }
                    }
                }
            }
            ArraySource::Forwarded(positions) => self.append_forwarded(
                positions.values.iter().cloned(),
                positions.unknown_tail,
                source,
                scoping,
                constants,
            ),
            ArraySource::Unknown(span) => {
                if !self.complete() {
                    self.unknown_tail = Some(Rc::from(owned_source_text(source, span)));
                }
            }
        }
    }

    pub(super) fn exact(&self, index: usize) -> (Option<String>, Option<String>) {
        self.prefix.get(index).map_or_else(
            || {
                (
                    None,
                    (index == self.prefix.len())
                        .then(|| self.unknown_tail.as_deref().map(str::to_owned))
                        .flatten(),
                )
            },
            |arg| (arg.string.clone(), arg.expression.clone()),
        )
    }

    pub(super) fn fetch_method(
        &self,
        input_is_static_string: bool,
        prototype_mutated: bool,
    ) -> (Option<String>, Option<String>, Option<String>) {
        if self.prefix.is_empty() && self.unknown_tail.is_some() {
            return (None, None, Some("unknown".into()));
        }
        let init = self.prefix.get(1).map_or_else(
            || {
                if self.unknown_tail.is_some() {
                    FetchInitMethod::Unknown
                } else {
                    FetchInitMethod::Missing
                }
            },
            |arg| arg.init.clone(),
        );
        method_from_init(init, input_is_static_string, prototype_mutated)
    }
}

#[derive(Debug, Clone)]
struct WitnessLink {
    previous: Option<Rc<Self>>,
    witness: ApiBindingWitness,
    dependency: Option<String>,
}

/// Receiver attachment and lexical capture describe one callable value.
/// A bound function is always captured, and a detached alias is always
/// captured but cannot be invoked directly with its original receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binding {
    Direct,
    Captured,
    Detached,
    Bound,
}

#[derive(Debug, Clone)]
pub(super) struct Callable {
    pub(super) kind: ApiKind,
    pub(super) receiver: Option<SymbolId>,
    binding: Binding,
    pub(super) constructor_captured: bool,
    pub(super) prefix: ApiArguments,
    witness: Option<Rc<WitnessLink>>,
    bound_object: Option<Span>,
    dispatch: Option<&'static str>,
    pub(super) forwarded_sink_span: Option<[u32; 2]>,
    namespace_dependencies: BTreeSet<&'static str>,
    factory_dependencies: BTreeSet<String>,
}

impl Callable {
    fn native(kind: ApiKind) -> Self {
        Self {
            kind,
            receiver: None,
            binding: Binding::Direct,
            constructor_captured: false,
            prefix: ApiArguments::default(),
            witness: None,
            bound_object: None,
            dispatch: None,
            forwarded_sink_span: None,
            namespace_dependencies: BTreeSet::new(),
            factory_dependencies: BTreeSet::new(),
        }
    }

    fn add_witness(&mut self, kind: &str, span: Span, dependency: Option<String>) {
        self.witness = Some(Rc::new(WitnessLink {
            previous: self.witness.take(),
            witness: ApiBindingWitness {
                kind: kind.to_owned(),
                start: span.start,
                end: span.end,
            },
            dependency,
        }));
    }

    pub(super) fn mark_forwarding(&mut self, witnesses: &[ApiBindingWitness], sink: Span) {
        self.dispatch = Some("wrapper");
        self.forwarded_sink_span = Some([sink.start, sink.end]);
        self.append_forwarding_witnesses(witnesses);
    }

    fn append_forwarding_witnesses(&mut self, witnesses: &[ApiBindingWitness]) {
        for witness in witnesses {
            self.add_witness(&witness.kind, Span::new(witness.start, witness.end), None);
        }
    }

    pub(super) fn mark_returned(
        &mut self,
        witnesses: &[ApiBindingWitness],
        dependencies: BTreeSet<String>,
    ) {
        self.capture_as_argument();
        self.dispatch = Some("wrapper");
        self.factory_dependencies.extend(dependencies);
        self.append_forwarding_witnesses(witnesses);
    }

    pub(super) fn is_returned(&self) -> bool {
        self.dispatch == Some("wrapper")
    }

    pub(super) const fn capture_as_argument(&mut self) {
        if !self.is_bound() {
            self.binding = if self.kind.needs_receiver() {
                Binding::Detached
            } else {
                Binding::Captured
            };
        }
    }

    pub(super) const fn is_captured(&self) -> bool {
        !matches!(self.binding, Binding::Direct)
    }

    pub(super) const fn is_bound(&self) -> bool {
        matches!(self.binding, Binding::Bound)
    }

    pub(super) fn witnesses(&self) -> Vec<ApiBindingWitness> {
        let mut result = Vec::new();
        let mut cursor = self.witness.as_deref();
        while let Some(link) = cursor {
            result.push(link.witness.clone());
            cursor = link.previous.as_deref();
        }
        result.reverse();
        result
    }

    pub(super) fn dispatch_dependencies(&self) -> BTreeSet<String> {
        let mut result = self
            .namespace_dependencies
            .iter()
            .map(|key| (*key).to_owned())
            .collect::<BTreeSet<_>>();
        result.extend(self.factory_dependencies.iter().cloned());
        let mut cursor = self.witness.as_deref();
        while let Some(link) = cursor {
            if let Some(key) = &link.dependency {
                result.insert(key.clone());
                if matches!(link.witness.kind.as_str(), "bind" | "call" | "apply") {
                    result.insert(format!("function_{}", link.witness.kind));
                }
            }
            cursor = link.previous.as_deref();
        }
        result
    }

    fn dispatch_member_family(&self, operation: &str) -> String {
        self.bound_object.map_or_else(
            || format!("{}_{operation}", self.kind.family()),
            |span| format!("bound_{operation}:{}:{}", span.start, span.end),
        )
    }

    /// A bound function is a distinct object, not an alias of its target.
    pub(super) fn mutation_object_path(&self) -> MutationPath {
        if let Some(function_span) = self.bound_object {
            return MutationPath::Bound {
                function_span,
                members: Vec::new(),
            };
        }
        MutationPath::Global(
            self.kind
                .canonical_path()
                .split('.')
                .map(|segment| Some(segment.to_owned()))
                .collect(),
        )
    }

    pub(super) const fn invocation_form(&self) -> &'static str {
        if let Some(dispatch) = self.dispatch {
            dispatch
        } else if self.is_bound() {
            "bound"
        } else if self.is_captured() {
            "alias"
        } else {
            "direct"
        }
    }

    pub(super) const fn callable_as(&self, constructor: bool) -> bool {
        self.kind.is_constructor() == constructor && !matches!(self.binding, Binding::Detached)
    }
}

#[derive(Debug, Clone)]
struct Available<T> {
    after: u32,
    value: T,
}

impl<T> Available<T> {
    fn at(&self, offset: u32) -> Option<&T> {
        (offset >= self.after).then_some(&self.value)
    }
}

#[derive(Clone, Debug)]
struct Namespace {
    path: String,
    witness: Option<Rc<WitnessLink>>,
    dependencies: BTreeSet<&'static str>,
}

fn global_root_dependency(path: &str) -> Option<&'static str> {
    match path.split('.').next()? {
        "window" => Some("namespace_window"),
        "self" => Some("namespace_self"),
        "globalThis" => Some("namespace_globalThis"),
        _ => None,
    }
}

impl Namespace {
    fn from_path(path: &str, witness: Option<Rc<WitnessLink>>) -> Option<Self> {
        let relative = path
            .strip_prefix("window.")
            .or_else(|| path.strip_prefix("globalThis."))
            .or_else(|| path.strip_prefix("self."))
            .unwrap_or(path);
        let canonical = match relative {
            "window" | "globalThis" | "self" => "globalThis",
            "navigator" | "Object" | "Reflect" | "Function" | "Object.prototype"
            | "Function.prototype" | "Array" | "Array.prototype" => relative,
            _ => return None,
        };
        Some(Self {
            path: canonical.to_owned(),
            witness,
            dependencies: global_root_dependency(path).into_iter().collect(),
        })
    }

    fn property(&self, name: &str) -> Option<String> {
        (!name.contains('.')).then(|| format!("{}.{name}", self.path))
    }

    fn child(&self, key: &str) -> Option<Self> {
        let mut child = Self::from_path(&self.property(key)?, self.witness.clone())?;
        child.dependencies.clone_from(&self.dependencies);
        Some(child)
    }

    fn callable(&self, key: &str) -> Option<Callable> {
        let kind = ApiKind::from_global(&self.property(key)?)?;
        let mut callable = Callable::native(kind);
        if self.witness.is_some() {
            callable.binding = Binding::Captured;
        }
        callable.witness.clone_from(&self.witness);
        callable
            .namespace_dependencies
            .clone_from(&self.dependencies);
        Some(callable)
    }
}

#[derive(Clone, Debug)]
enum NamespaceValue {
    Namespace(Namespace),
    Callable(Callable),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DispatchMode {
    Call,
    Apply,
    ReflectApply,
}

impl DispatchMode {
    fn reflect(self) -> bool {
        self == Self::ReflectApply
    }

    fn receiver_index(self) -> usize {
        usize::from(self.reflect())
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Apply => "apply",
            Self::ReflectApply => "reflect_apply",
        }
    }
}

/// The native operation and its result allocation location may differ
/// when a source-local factory creates the bound callable.
#[derive(Clone, Copy)]
pub(super) struct BindingSite {
    pub(super) operation: Span,
    pub(super) allocation: Span,
}

#[derive(Clone, Copy)]
pub(super) struct DispatchOperands<'s, 'e, 'a> {
    pub(super) original_object: &'e Expression<'a>,
    pub(super) object: &'e Expression<'a>,
    pub(super) key: &'s str,
    pub(super) original_args: &'e [Argument<'a>],
    pub(super) args: &'s PositionalArguments<'e, 'a>,
    pub(super) span: Span,
}

/// The argument is neither a recognized receiver expression nor a
/// receiver-independent value for this callable.
struct UnsupportedReceiver;

struct DispatchHead {
    mode: DispatchMode,
    reflective_namespace: Option<Namespace>,
}

pub(super) struct DispatchInvocation {
    pub(super) callable: Callable,
    pub(super) receiver_ref: Option<ReferenceId>,
}

#[derive(Default)]
pub(super) struct CallableIndex {
    aliases: BTreeMap<SymbolId, Available<Callable>>,
    namespaces: BTreeMap<SymbolId, Available<Namespace>>,
    xhr: BTreeMap<SymbolId, Available<Callable>>,
    returned_values: BTreeMap<(u32, u32), Callable>,
}

pub(super) fn member_parts<'a, 'e>(
    expr: &'e Expression<'a>,
    scoping: &Scoping,
    constants: &ProvenConstantEnvironment,
) -> Option<(&'e Expression<'a>, String)> {
    match expr.without_parentheses() {
        Expression::StaticMemberExpression(member) if !member.optional => {
            Some((&member.object, member.property.name.to_string()))
        }
        Expression::ComputedMemberExpression(member) if !member.optional => Some((
            &member.object,
            static_string(&member.expression, scoping, constants)?,
        )),
        _ => None,
    }
}

fn is_global_receiver(path: &str) -> bool {
    matches!(path, "window" | "globalThis" | "self")
}

fn is_navigator_receiver(path: &str) -> bool {
    matches!(
        path,
        "navigator" | "window.navigator" | "globalThis.navigator" | "self.navigator"
    )
}

impl CallableIndex {
    pub(super) fn collect(
        program: &Program<'_>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Self {
        let mut collector = BindingCollector {
            source,
            scoping,
            constants,
            index: Self::default(),
        };
        collector.visit_program(program);
        collector.index
    }

    /// Register proven factory outputs before mutation/receiver analysis.
    /// Bind allocation identity is tied to the factory invocation site.
    pub(super) fn record_returned_value(&mut self, span: Span, callable: Callable) {
        self.returned_values
            .insert((span.start, span.end), callable);
    }

    pub(super) fn record_returned_alias(
        &mut self,
        declaration: &VariableDeclarator<'_>,
        scoping: &Scoping,
        mut callable: Callable,
    ) {
        let Some(symbol) = declaration
            .id
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return;
        };
        if scoping.symbol_flags(symbol).is_const_variable()
            && scoping.symbol_redeclarations(symbol).is_empty()
            && symbol_has_no_reference_writes(scoping, symbol)
        {
            callable.capture_as_argument();
            callable.add_witness("wrapper_return_alias", declaration.span, None);
            self.aliases.insert(
                symbol,
                Available {
                    after: declaration.span.end,
                    value: callable,
                },
            );
        }
    }

    fn namespace(
        &self,
        expr: &Expression<'_>,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<Namespace> {
        if let Some(path) = global_path(scoping, constants, expr) {
            return Namespace::from_path(&path, None);
        }
        if let Some(symbol) = parenthesized_expression_symbol(scoping, expr) {
            return self.namespaces.get(&symbol)?.at(expr.span().start).cloned();
        }
        let (object, key) = member_parts(expr, scoping, constants)?;
        let parent = self.namespace(object, scoping, constants)?;
        parent.child(&key)
    }

    pub(super) fn namespace_path(
        &self,
        expr: &Expression<'_>,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<Vec<Option<String>>> {
        let namespace = self.namespace(expr, scoping, constants)?;
        Some(
            namespace
                .path
                .split('.')
                .map(|part| Some(part.to_owned()))
                .collect(),
        )
    }

    pub(super) fn intrinsic_path(
        &self,
        expr: &Expression<'_>,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<String> {
        let (object, key) = member_parts(expr, scoping, constants)?;
        self.namespace(object, scoping, constants)?.property(&key)
    }

    pub(super) fn resolve(
        &self,
        expr: &Expression<'_>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<Callable> {
        let expr = expr.without_parentheses();
        if let Some(path) = global_path(scoping, constants, expr)
            && let Some(kind) = ApiKind::from_global(&path)
        {
            let mut callable = Callable::native(kind);
            callable
                .namespace_dependencies
                .extend(global_root_dependency(&path));
            return Some(callable);
        }
        if let Some(symbol) = parenthesized_expression_symbol(scoping, expr) {
            return self.aliases.get(&symbol)?.at(expr.span().start).cloned();
        }
        if let Some((object, key)) = member_parts(expr, scoping, constants) {
            if let Some(namespace) = self.namespace(object, scoping, constants)
                && let Some(callable) = namespace.callable(&key)
            {
                return Some(callable);
            }
            if key == "open" {
                let symbol = parenthesized_expression_symbol(scoping, object)?;
                let constructor = self.xhr.get(&symbol)?.at(object.span().start)?;
                let mut callable = Callable::native(ApiKind::XhrOpen);
                callable.receiver = Some(symbol);
                callable.constructor_captured = constructor.is_captured();
                callable.witness.clone_from(&constructor.witness);
                callable
                    .namespace_dependencies
                    .clone_from(&constructor.namespace_dependencies);
                return Some(callable);
            }
        }
        if let Expression::CallExpression(call) = expr {
            return self
                .returned_values
                .get(&(call.span.start, call.span.end))
                .cloned()
                .or_else(|| self.resolve_bind(call, source, scoping, constants));
        }
        None
    }

    pub(super) fn resolve_bind(
        &self,
        call: &CallExpression<'_>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<Callable> {
        if call.optional {
            return None;
        }
        let (object, key) = member_parts(&call.callee, scoping, constants)?;
        if key != "bind" {
            return None;
        }
        let callable = self.resolve(object, source, scoping, constants)?;
        let args = PositionalArguments::from_syntax(&call.arguments, 3);
        self.bind_values(
            callable,
            &args,
            BindingSite {
                operation: call.span,
                allocation: call.span,
            },
            source,
            scoping,
            constants,
        )
    }

    /// Bind an already resolved callable with captured positional arguments.
    /// A factory's bind witness describes the native operation; its outer
    /// invocation site identifies the newly allocated function object.
    pub(super) fn bind_values(
        &self,
        mut callable: Callable,
        args: &PositionalArguments<'_, '_>,
        site: BindingSite,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<Callable> {
        let receiver_value = args.value(0);
        let receiver = Self::receiver_expression(&callable, &receiver_value).ok()?;
        if !self.valid_receiver(&callable, receiver, scoping, constants) {
            return None;
        }
        self.add_receiver_dependencies(&mut callable, receiver, scoping, constants);
        let dependency = callable.dispatch_member_family("bind");
        callable.add_witness("bind", site.operation, Some(dependency));
        callable.prefix.append_forwarded(
            args.values.iter().skip(1).cloned(),
            args.unknown_tail,
            source,
            scoping,
            constants,
        );
        callable.binding = Binding::Bound;
        callable.bound_object = Some(site.allocation);
        Some(callable)
    }

    fn receiver_expression<'e, 'a>(
        callable: &Callable,
        value: &ForwardedValue<'e, 'a>,
    ) -> std::result::Result<Option<&'e Expression<'a>>, UnsupportedReceiver> {
        match value {
            ForwardedValue::Expression(expr) => Ok(Some(expr)),
            ForwardedValue::Missing => Ok(None),
            ForwardedValue::Primitive { value, .. }
                if matches!(
                    value.as_ref(),
                    StaticPrimitiveValue::Null | StaticPrimitiveValue::Undefined
                ) =>
            {
                Ok(None)
            }
            _ if callable.is_bound() || callable.kind.is_constructor() => Ok(None),
            _ => Err(UnsupportedReceiver),
        }
    }

    fn valid_receiver(
        &self,
        callable: &Callable,
        receiver: Option<&Expression<'_>>,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> bool {
        let namespace = receiver.and_then(|expr| self.namespace(expr, scoping, constants));
        let path = namespace.as_ref().map(|ns| ns.path.as_str());
        callable.is_bound()
            || callable.kind.is_constructor()
            || match callable.kind {
                ApiKind::Fetch => {
                    receiver.is_none_or(|expr| {
                        matches!(expr.without_parentheses(), Expression::NullLiteral(_))
                            || global_path(scoping, constants, expr).as_deref() == Some("undefined")
                    }) || path.is_some_and(is_global_receiver)
                }
                ApiKind::Beacon => path.is_some_and(is_navigator_receiver),
                ApiKind::XhrOpen => receiver.is_some_and(|expr| {
                    parenthesized_expression_symbol(scoping, expr) == callable.receiver
                }),
                ApiKind::WebSocket | ApiKind::XhrConstructor => true,
            }
    }

    fn add_receiver_dependencies(
        &self,
        callable: &mut Callable,
        receiver: Option<&Expression<'_>>,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) {
        // Rebinding an already bound function ignores the supplied receiver.
        if callable.is_bound() || callable.kind.is_constructor() {
            return;
        }
        if let Some(namespace) = receiver.and_then(|expr| self.namespace(expr, scoping, constants))
        {
            callable
                .namespace_dependencies
                .extend(namespace.dependencies);
        }
    }

    fn dispatch_head(
        &self,
        object: &Expression<'_>,
        key: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<DispatchHead> {
        let reflective_namespace = self
            .namespace(object, scoping, constants)
            .filter(|namespace| key == "apply" && namespace.path == "Reflect");
        let mode = if reflective_namespace.is_some() {
            DispatchMode::ReflectApply
        } else {
            match key {
                "call" => DispatchMode::Call,
                "apply" => DispatchMode::Apply,
                _ => return None,
            }
        };
        Some(DispatchHead {
            mode,
            reflective_namespace,
        })
    }

    fn prepare_dispatch(
        &self,
        head: DispatchHead,
        mut callable: Callable,
        receiver: Option<&Expression<'_>>,
        span: Span,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<DispatchInvocation> {
        if callable.kind.is_constructor()
            || !self.valid_receiver(&callable, receiver, scoping, constants)
        {
            return None;
        }
        self.add_receiver_dependencies(&mut callable, receiver, scoping, constants);
        if let Some(namespace) = head.reflective_namespace {
            callable
                .namespace_dependencies
                .extend(namespace.dependencies);
        }
        let receiver_ref = receiver
            .filter(|expr| {
                callable.receiver.is_some()
                    && parenthesized_expression_symbol(scoping, expr) == callable.receiver
            })
            .and_then(parenthesized_reference_id);
        let operation = head.mode.name();
        let dependency = if head.mode.reflect() {
            operation.to_owned()
        } else {
            callable.dispatch_member_family(operation)
        };
        if matches!(callable.binding, Binding::Detached) {
            callable.binding = Binding::Captured;
        }
        if !callable.is_returned() {
            callable.dispatch = Some(operation);
        }
        callable.add_witness(operation, span, Some(dependency));
        Some(DispatchInvocation {
            callable,
            receiver_ref,
        })
    }

    /// Resolve a native dispatch from positional value origins. Both the
    /// syntax-only path and wrapper specialization use this exact routing:
    /// receiver, target (Reflect), bound prefixes and array-like arguments.
    pub(super) fn resolve_dispatch_values(
        &self,
        operands: DispatchOperands<'_, '_, '_>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<DispatchInvocation> {
        let head = self.dispatch_head(operands.object, operands.key, scoping, constants)?;
        let mode = head.mode;
        let (target, captured) = if mode.reflect() {
            let target = operands.args.value(0).expression()?;
            let original = operands
                .original_args
                .first()
                .and_then(Argument::as_expression);
            (
                target,
                !original.is_some_and(|expr| std::ptr::eq(expr, target)),
            )
        } else {
            (
                operands.object,
                !std::ptr::eq(operands.original_object, operands.object),
            )
        };
        let mut callable = self.resolve(target, source, scoping, constants)?;
        if captured {
            callable.capture_as_argument();
        }
        let offset = mode.receiver_index();
        let receiver_value = operands.args.value(offset);
        let receiver = Self::receiver_expression(&callable, &receiver_value).ok()?;
        let mut dispatch =
            self.prepare_dispatch(head, callable, receiver, operands.span, scoping, constants)?;
        if mode == DispatchMode::Call {
            dispatch.callable.prefix.append_forwarded(
                operands.args.values.iter().skip(offset + 1).cloned(),
                operands.args.unknown_tail,
                source,
                scoping,
                constants,
            );
        } else {
            let array = apply_array_source(
                operands.args.value(offset + 1),
                mode,
                scoping,
                constants,
                operands.span,
            )?;
            dispatch
                .callable
                .prefix
                .append_array_source(array, source, scoping, constants);
        }
        Some(dispatch)
    }

    pub(super) fn resolve_dispatch(
        &self,
        call: &CallExpression<'_>,
        source: &str,
        scoping: &Scoping,
        constants: &ProvenConstantEnvironment,
    ) -> Option<DispatchInvocation> {
        if call.optional {
            return None;
        }
        let (object, key) = member_parts(&call.callee, scoping, constants)?;
        // Reflect target, receiver, and two sink positions suffice.
        let args = PositionalArguments::from_syntax(&call.arguments, 4);
        self.resolve_dispatch_values(
            DispatchOperands {
                original_object: object,
                object,
                key: &key,
                original_args: &call.arguments,
                args: &args,
                span: call.span,
            },
            source,
            scoping,
            constants,
        )
    }
}

struct BindingCollector<'s, 'c> {
    source: &'s str,
    scoping: &'c Scoping,
    constants: &'c ProvenConstantEnvironment,
    index: CallableIndex,
}

impl BindingCollector<'_, '_> {
    fn resolve(&self, expr: &Expression<'_>) -> Option<Callable> {
        self.index
            .resolve(expr, self.source, self.scoping, self.constants)
    }

    fn bind_value(
        &mut self,
        pattern: &BindingPattern<'_>,
        value: NamespaceValue,
        span: Span,
        after: u32,
        kind: &str,
    ) {
        match pattern {
            BindingPattern::BindingIdentifier(identifier) => {
                let Some(symbol) = identifier.symbol_id.get() else {
                    return;
                };
                if !symbol_has_no_reference_writes(self.scoping, symbol) {
                    return;
                }
                match value {
                    NamespaceValue::Callable(mut callable) => {
                        callable.capture_as_argument();
                        callable.add_witness(kind, span, None);
                        self.index.aliases.insert(
                            symbol,
                            Available {
                                after,
                                value: callable,
                            },
                        );
                    }
                    NamespaceValue::Namespace(mut namespace) => {
                        namespace.witness = Some(Rc::new(WitnessLink {
                            previous: namespace.witness.take(),
                            witness: ApiBindingWitness {
                                kind: kind.to_owned(),
                                start: span.start,
                                end: span.end,
                            },
                            dependency: None,
                        }));
                        self.index.namespaces.insert(
                            symbol,
                            Available {
                                after,
                                value: namespace,
                            },
                        );
                    }
                }
            }
            BindingPattern::ObjectPattern(object) => {
                let NamespaceValue::Namespace(namespace) = value else {
                    return;
                };
                for property in &object.properties {
                    let key = exact_property_key_utf8(&property.key, |expr| {
                        self.constants.exact_primitive(expr, self.scoping)
                    });
                    let Some(key) = key else {
                        continue;
                    };
                    let property_value = namespace
                        .callable(&key)
                        .map(NamespaceValue::Callable)
                        .or_else(|| namespace.child(&key).map(NamespaceValue::Namespace));
                    if let Some(value) = property_value {
                        self.bind_value(
                            &property.value,
                            value,
                            property.span,
                            after,
                            "destructure",
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn record(&mut self, declaration: &VariableDeclarator<'_>, immutable: bool) {
        let Some(init) = declaration.init.as_ref() else {
            return;
        };
        if immutable {
            let value = self
                .resolve(init)
                .map(NamespaceValue::Callable)
                .or_else(|| {
                    self.index
                        .namespace(init, self.scoping, self.constants)
                        .map(NamespaceValue::Namespace)
                });
            if let Some(value) = value {
                self.bind_value(
                    &declaration.id,
                    value,
                    declaration.span,
                    declaration.span.end,
                    "const_alias",
                );
                return;
            }
        }
        let BindingPattern::BindingIdentifier(identifier) = &declaration.id else {
            return;
        };
        let Some(symbol) = identifier.symbol_id.get() else {
            return;
        };
        if !symbol_has_no_reference_writes(self.scoping, symbol) {
            return;
        }
        if let Expression::NewExpression(new) = init.without_parentheses()
            && let Some(constructor) = self.resolve(&new.callee)
            && constructor.kind == ApiKind::XhrConstructor
        {
            self.index.xhr.insert(
                symbol,
                Available {
                    after: declaration.span.end,
                    value: constructor,
                },
            );
        }
    }
}

impl<'a> Visit<'a> for BindingCollector<'_, '_> {
    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        for declarator in &declaration.declarations {
            self.record(
                declarator,
                declaration.kind == VariableDeclarationKind::Const,
            );
            walk::walk_variable_declarator(self, declarator);
        }
    }
}
