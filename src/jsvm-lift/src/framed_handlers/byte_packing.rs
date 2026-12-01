//! Exact whole-byte provenance for Number arithmetic and Int32 operators.
//!
//! Six complete unsigned bytes fit in an exactly representable JS Number.
//! Bitwise operations instead have the four-byte Int32/Uint32 domain.
//! A signed result denotes the sign contribution of output byte three.
const NUMBER_BYTES: usize = 6;
const BITWISE_BYTES: usize = 4;
const SIGN_BYTE: usize = BITWISE_BYTES - 1;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(super) struct BytePacking {
    fields: [Option<i64>; NUMBER_BYTES],
    signed: bool,
}

impl BytePacking {
    pub(super) const fn byte(offset: i64) -> Self {
        Self {
            fields: [Some(offset), None, None, None, None, None],
            signed: false,
        }
    }

    pub(super) const fn signed(self) -> bool {
        self.signed
    }

    /// The complete, densely packed output byte positions, least significant first.
    pub(super) fn dense_offsets(self) -> Option<Vec<i64>> {
        let width = self.fields.iter().rposition(Option::is_some)? + 1;
        self.fields[..width].iter().copied().collect()
    }

    /// Exact integer domain of a dense packed value. No assumptions about
    /// correlations between repeated reads are needed for these bounds.
    pub(super) fn range(self) -> Option<(i64, i64)> {
        let width = self.dense_offsets()?.len();
        let bits = 8 * width;
        if self.signed {
            // Signedness belongs to byte three, even when exact Number
            // addition subsequently adds higher unsigned bytes.
            if width < BITWISE_BYTES {
                return None;
            }
            let sign = 1_i64 << (8 * BITWISE_BYTES - 1);
            Some((-sign, (1_i64 << bits) - 1 - sign))
        } else {
            Some((0, (1_i64 << bits) - 1))
        }
    }

    fn fits_bitwise(self) -> bool {
        self.fields[BITWISE_BYTES..].iter().all(Option::is_none)
    }

    pub(super) fn bitwise_identity(mut self, unsigned: bool) -> Option<Self> {
        if !self.fits_bitwise() {
            return None;
        }
        self.signed = !unsigned && self.fields[SIGN_BYTE].is_some();
        Some(self)
    }

    /// Addition, OR, and XOR coincide for nonoverlapping byte positions,
    /// except for the signedness imposed by JavaScript bitwise coercion.
    pub(super) fn combine(mut self, other: Self, bitwise: bool) -> Option<Self> {
        if bitwise && !(self.fits_bitwise() && other.fits_bitwise()) {
            return None;
        }
        for (destination, source) in self.fields.iter_mut().zip(other.fields) {
            if source.is_some() {
                if destination.is_some() {
                    return None;
                }
                *destination = source;
            }
        }
        self.signed = if bitwise {
            self.fields[SIGN_BYTE].is_some()
        } else {
            self.signed || other.signed
        };
        Some(self)
    }

    fn move_left(self, bytes: usize, limit: usize) -> Option<Self> {
        let mut fields = [None; NUMBER_BYTES];
        for (position, source) in self.fields.iter().enumerate() {
            if let Some(offset) = source {
                let destination = position.checked_add(bytes)?;
                if destination >= limit {
                    return None;
                }
                fields[destination] = Some(*offset);
            }
        }
        Some(Self {
            fields,
            signed: false,
        })
    }

    /// Multiply by a byte-position weight without losing precision or
    /// pretending a negative Int32 is an unsigned byte vector.
    pub(super) fn scale(self, factor: i64) -> Option<Self> {
        let factor = u64::try_from(factor).ok()?;
        if !factor.is_power_of_two() || factor.trailing_zeros() % 8 != 0 {
            return None;
        }
        if factor == 1 {
            return Some(self);
        }
        if self.signed {
            return None;
        }
        self.move_left(
            usize::try_from(factor.trailing_zeros() / 8).ok()?,
            NUMBER_BYTES,
        )
    }

    pub(super) fn shift_left(self, count: i64) -> Option<Self> {
        let count = crate::numeric::js_uint32_from_i64(count) & 31;
        if count % 8 != 0 || !self.fits_bitwise() {
            return None;
        }
        self.move_left(usize::try_from(count / 8).ok()?, BITWISE_BYTES)?
            .bitwise_identity(false)
    }

    pub(super) fn shift_right(self, count: i64, unsigned: bool) -> Option<Self> {
        let count = crate::numeric::js_uint32_from_i64(count) & 31;
        if count % 8 != 0 || !self.fits_bitwise() {
            return None;
        }
        if count == 0 {
            return self.bitwise_identity(unsigned);
        }
        // A signed right shift of a possibly negative word replicates sign
        // bits. That is not a whole-byte permutation.
        if !unsigned && self.fields[SIGN_BYTE].is_some() {
            return None;
        }
        let bytes = usize::try_from(count / 8).ok()?;
        let mut fields = [None; NUMBER_BYTES];
        fields[..BITWISE_BYTES - bytes].copy_from_slice(&self.fields[bytes..BITWISE_BYTES]);
        Some(Self {
            fields,
            signed: false,
        })
    }

    /// A whole-byte mask may preserve or discard existing fields, never
    /// synthesize a partially known byte. Lost reads cannot pass the final
    /// complete-reader certificate.
    pub(super) fn mask(mut self, mask: i64) -> Option<Self> {
        if !self.fits_bitwise() {
            return None;
        }
        for (field, mask) in self
            .fields
            .iter_mut()
            .zip(crate::numeric::js_uint32_from_i64(mask).to_le_bytes())
        {
            if field.is_none() {
                continue;
            }
            match mask {
                0 => *field = None,
                255 => {}
                _ => return None,
            }
        }
        self.bitwise_identity(false)
    }
}
