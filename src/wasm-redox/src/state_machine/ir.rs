use waffle::{FunctionBody, Operator, Value, ValueDef};

pub(super) fn i32_const(body: &FunctionBody, value: Value) -> Option<u32> {
    let value = body.resolve_alias(value);
    match body.values[value] {
        ValueDef::Operator(Operator::I32Const { value }, _, _) => Some(value),
        _ => None,
    }
}

pub(super) fn operator_family(op: &Operator) -> String {
    let rendered = op.to_string();
    rendered
        .split_once('<')
        .map_or(rendered.as_str(), |(family, _)| family)
        .to_owned()
}

pub(super) fn entry_parameter_index(body: &FunctionBody, value: Value) -> Option<usize> {
    let ValueDef::BlockParam(block, index, _) = body.values[body.resolve_alias(value)] else {
        return None;
    };
    let index = usize::try_from(index).ok()?;
    (block == body.entry && index < body.n_params).then_some(index)
}

pub(super) fn table_get_slot(body: &FunctionBody, value: Value) -> Option<Value> {
    let value = body.resolve_alias(value);
    let ValueDef::Operator(Operator::TableGet { .. }, args, _) = &body.values[value] else {
        return None;
    };
    let [slot] = &body.arg_pool[*args] else {
        return None;
    };
    Some(*slot)
}
