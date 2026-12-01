//! Recognize the dispatch table lookup in an existing ordered cursor-effect
//! certificate. No assumption about the fetched value's runtime callability.
use super::{ByteOrder, IntegerField, StreamOrigin};
use crate::framed_handlers::{
    byte_packing::BytePacking,
    cursor_effect::{AuxiliaryAddress, CursorEffectEvidence, EffectValue, MemoryEvent},
};

fn opcode_field(packing: BytePacking, origin: StreamOrigin, width: usize) -> Option<IntegerField> {
    if packing.signed() || width == 0 {
        return None;
    }
    let offsets = packing.dense_offsets()?;
    if offsets.len() != width {
        return None;
    }
    let order = offsets
        .into_iter()
        .map(|offset| usize::try_from(offset.checked_sub(origin.stream_base)?).ok())
        .collect::<Option<Vec<_>>>()?;
    let order = if width == 1 || order.iter().copied().eq((0..width).rev()) {
        ByteOrder::Big
    } else if order.iter().copied().eq(0..width) {
        ByteOrder::Little
    } else {
        return None;
    };
    Some(IntegerField {
        offset: 0,
        width,
        order,
    })
}

pub(super) fn dispatch_fetch(proof: &CursorEffectEvidence) -> Option<(i64, IntegerField)> {
    let [path] = proof.paths.as_slice() else {
        return None;
    };
    let width = path.forward_width?;
    if proof.parameters != 0
        || !path.integer_expressions.is_empty()
        || !matches!(path.returned, EffectValue::Undefined)
    {
        return None;
    }
    let mut lookup = None;
    let mut copied = false;
    let mut destinations = Vec::new();
    for (index, event) in path.events.iter().enumerate() {
        match event {
            MemoryEvent::ReadCursor {
                value: EffectValue::Cursor { .. },
                ..
            }
            | MemoryEvent::ReadStream { .. }
            | MemoryEvent::WriteCursor {
                value: EffectValue::Cursor { .. },
                ..
            } => {}
            MemoryEvent::ReadAuxiliary {
                address: AuxiliaryAddress::PackedIndex { base, packing },
                ..
            } if lookup.is_none() => {
                let field = opcode_field(*packing, proof.origin, width)?;
                lookup = Some((index, *base, field, packing.dense_offsets()?));
            }
            MemoryEvent::WriteAuxiliary {
                address: AuxiliaryAddress::Fixed { address },
                value,
                ..
            } => {
                let (event, _, _, offsets) = lookup.as_ref()?;
                if destinations.contains(address) {
                    return None;
                }
                destinations.push(*address);
                match value {
                    EffectValue::AuxiliaryRead { event: read } if read == event && !copied => {
                        copied = true;
                    }
                    EffectValue::PackedBytes { packing }
                        if !packing.signed()
                            && packing.dense_offsets().as_ref() == Some(offsets) => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    let (_, base, field, _) = lookup?;
    let maximum = (1_i64 << (field.width * 8)).checked_sub(1)?;
    let last = base.checked_add(maximum)?;
    (copied
        && destinations
            .iter()
            .all(|address| !(base..=last).contains(address)))
    .then_some((base, field))
}
