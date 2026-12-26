// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! [`Decimal`]: the unbounded `xsd:decimal` value — a big-integer coefficient and
//! an unbounded scale.

use std::cmp::Ordering;
use std::fmt;
use std::ops::{Add, Neg, Sub};

use super::binary::{BINARY32, BINARY64, decompose_f32, decompose_f64};
use super::cost::{self, Cost};
use super::error::{ExactError, ExactKind};
use super::integer::{Integer, forward_by_value};
use super::rounding::{DivisionPolicy, Rounding};
use crate::bigint::BigInt;
use crate::numeric::Decimal as BoundedDecimal;

/// The bounded decimal's largest scale.
const BOUNDED_MAX_SCALE: u32 = 18;

/// Powers of ten that fit `i128`: `10^0` through `10^38`.
const MAX_I128_POW10: u32 = 38;

/// Native prepared decimal text: decimal groups plus the original canonical scale.
#[derive(Debug)]
pub struct PreparedDecimalText {
    digits: crate::bigint::PreparedDecimalDigits,
    scale: usize,
    length: usize,
    /// Spell a whole-number value with a point and one fractional zero.
    point_required: bool,
}

struct DecimalPointWriter<'a, W: fmt::Write + ?Sized> {
    out: &'a mut W,
    split: usize,
    seen: usize,
    inserted: bool,
}

impl<W: fmt::Write + ?Sized> fmt::Write for DecimalPointWriter<'_, W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.seen.checked_add(text.len()).ok_or(fmt::Error)?;
        if !self.inserted && end >= self.split {
            let split = self.split - self.seen;
            self.out.write_str(&text[..split])?;
            self.out.write_str(".")?;
            self.out.write_str(&text[split..])?;
            self.inserted = true;
        } else {
            self.out.write_str(text)?;
        }
        self.seen = end;
        Ok(())
    }
}

impl PreparedDecimalText {
    fn from_coefficient(
        coefficient: &BigInt,
        scale: u32,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        Self::from_digits(coefficient.prepare_decimal_digits()?, scale)
    }

    fn from_digits(
        digits: crate::bigint::PreparedDecimalDigits,
        scale: u32,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        use crate::bigint::LimbScratchError::SizeOverflow;
        let scale = usize::try_from(scale).map_err(|_| SizeOverflow)?;
        let body = if scale == 0 {
            digits.digits_len()
        } else if digits.digits_len() > scale {
            digits.digits_len().checked_add(1).ok_or(SizeOverflow)?
        } else {
            scale.checked_add(2).ok_or(SizeOverflow)?
        };
        let length = body
            .checked_add(usize::from(digits.is_negative()))
            .ok_or(SizeOverflow)?;
        Ok(Self {
            digits,
            scale,
            length,
            point_required: false,
        })
    }

    /// The same value spelled with a decimal point and at least one fractional
    /// digit: a whole number `4` becomes `4.0`, every other value is unchanged.
    /// This is the form of a decimal an operation computes; the XSD 1.1
    /// canonical form ([`Decimal::canonical_lexical`]) is the one without it.
    #[must_use]
    pub const fn with_required_point(mut self) -> Self {
        if self.scale == 0 && !self.point_required {
            self.point_required = true;
            self.length += 2;
        }
        self
    }

    /// Exact final length, known before allocating an output destination.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.length
    }
    /// Decimal lexical text is never empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        false
    }
    /// Decimal digits before the point, counting the canonical zero before a
    /// purely fractional coefficient.
    #[must_use]
    pub fn integer_digits(&self) -> usize {
        self.digits.digits_len().saturating_sub(self.scale).max(1)
    }
    /// Actual surviving decimal-group temporary capacity.
    #[must_use]
    pub fn temporary_bytes(&self) -> usize {
        self.digits.heap_bytes()
    }

    #[allow(
        clippy::inline_always,
        reason = "measured canonical rendering must retain prepared widths through the destination writer"
    )]
    #[inline(always)]
    pub(crate) fn write_fmt<W: fmt::Write + ?Sized>(&self, out: &mut W) -> fmt::Result {
        if self.digits.is_negative() {
            out.write_str("-")?;
        }
        if self.scale == 0 {
            self.digits.write_unsigned(out)?;
            return if self.point_required {
                out.write_str(".0")
            } else {
                Ok(())
            };
        }
        if self.digits.digits_len() > self.scale {
            self.digits.write_unsigned(&mut DecimalPointWriter {
                out,
                split: self.digits.digits_len() - self.scale,
                seen: 0,
                inserted: false,
            })
        } else {
            out.write_str("0.")?;
            let mut padding = self.scale - self.digits.digits_len();
            const ZEROS: &str = "00000000000000000000000000000000";
            while padding >= ZEROS.len() {
                out.write_str(ZEROS)?;
                padding -= ZEROS.len();
            }
            out.write_str(&ZEROS[..padding])?;
            self.digits.write_unsigned(out)
        }
    }

    /// Append without growing an admitted output String.
    /// # Errors
    /// Refuses insufficient full capacity before changing the output.
    pub fn write_to(&self, out: &mut String) -> Result<(), crate::numeric::NumericRenderError> {
        let available = out.capacity() - out.len();
        if self.length > available {
            return Err(crate::numeric::NumericRenderError::DestinationTooSmall {
                required_bytes: self.length,
                available_bytes: available,
            });
        }
        self.write_fmt(out)
            .expect("prepared decimal fits the checked String capacity");
        Ok(())
    }
}

/// Native decimal conversion or the original lexical destination refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecimalTextError {
    /// Checked native group conversion or its fallible destination failed.
    Numeric(crate::bigint::LimbScratchError),
    /// The original physical owner refused a lexical buffer or its layout.
    Storage(purrdf_lex::allocation::StorageError),
}

impl thin_rust_error::StructuredError for DecimalTextError {
    thin_rust_error::error_visit! {
        Numeric(error) => "decimal-text-numeric" { "cause" => Cause(error) },
        Storage(error) => "decimal-text-storage" { "cause" => Cause(error) },
    }
}

impl fmt::Display for DecimalTextError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(error) => error.fmt(output),
            Self::Storage(error) => error.fmt(output),
        }
    }
}

impl std::error::Error for DecimalTextError {}

thin_rust_error::variant_from!(DecimalTextError {
    Storage(purrdf_lex::allocation::StorageError),
    Numeric(crate::bigint::LimbScratchError),
});

/// Append `coefficient × 10^-scale` through the shared native decimal renderer.
///
/// Fractional trailing zeros and negative zero are suppressed. The original
/// owner admits the complete group conversion before it starts, then admits
/// actual destination growth while the original buffer is still alive. Group
/// scratch dies before its original allowance is released; output stays under
/// the same account until destruction or ownership-carrying publication.
///
/// # Errors
/// Distinguishes native numerical storage from lexical layout, admission, and
/// allocator refusal. No source magnitude copy or intermediate String is made.
pub fn append_scaled_integer_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    coefficient: &BigInt,
    scale: u32,
    output: &mut String,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<(), DecimalTextError> {
    use purrdf_lex::allocation::StorageError;
    if coefficient.is_zero() {
        return memory.push_str(output, "0").map_err(Into::into);
    }
    let layout = coefficient.decimal_render_layout(scale)?;
    let temporary = layout.temporary_bytes();
    memory.add_bytes(temporary)?;
    let result = (|| {
        let prepared = PreparedDecimalText::from_coefficient(coefficient, scale)?;
        let required = output
            .len()
            .checked_add(prepared.len())
            .ok_or(StorageError::SizeOverflow)?;
        memory.reserve_string(output, required)?;
        prepared
            .write_fmt(output)
            .map_err(|_| StorageError::FormattingFailed)?;
        if scale != 0 {
            let fraction = output.trim_end_matches('0');
            let end = fraction.strip_suffix('.').unwrap_or(fraction).len();
            output.truncate(end);
        }
        Ok(())
    })();
    // The prepared group payload has died, including on an earlier refusal.
    // Never replace that original error with a later sticky-account refund.
    let refund = memory
        .release_bytes(temporary)
        .map_err(DecimalTextError::from);
    match result {
        Ok(()) => refund,
        Err(original) => Err(original),
    }
}

/// An `xsd:decimal` of any magnitude and any number of fractional digits:
/// `unscaled × 10^-scale`.
///
/// # Canonical form
///
/// The coefficient carries no trailing zero while the scale is positive, and zero
/// is `0 × 10^0`, so every value has exactly one representation: the derived
/// equality and hash are value equality and value hash, `scale` is the number of
/// fractional digits the canonical lexical form shows, and that form is a direct
/// rendering with no trimming. Every operation returns the canonical form.
///
/// Addition, subtraction and negation are exact and total. Multiplication is
/// exact and fails only when the result's scale would pass `u32::MAX` digits
/// ([`ExactError::ScaleOverflow`]). Division follows a caller-chosen
/// [`DivisionPolicy`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Decimal {
    unscaled: Integer,
    scale: u32,
}

impl thin_rust_error::StructuredError for Decimal {
    thin_rust_error::error_visit! {
        @record self { unscaled, scale } => "xsd-exact-decimal" {
            "unscaled" => Record(&self.unscaled), "scale" => Unsigned(u128::from(self.scale)),
        }
    }
}

impl Decimal {
    /// Zero.
    pub const ZERO: Self = Self {
        unscaled: Integer::ZERO,
        scale: 0,
    };

    /// One.
    pub const ONE: Self = Self {
        unscaled: Integer::ONE,
        scale: 0,
    };

    /// The value `unscaled × 10^-scale`, canonicalized.
    #[must_use]
    pub fn new(unscaled: Integer, scale: u32) -> Self {
        Self::new_using(unscaled, scale, &crate::bigint::scratch::Unbounded)
            .expect("unbounded integer storage")
    }

    pub(crate) fn new_using(
        unscaled: Integer,
        scale: u32,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        if unscaled.is_zero() {
            return Ok(Self::ZERO);
        }
        if scale == 0 {
            return Ok(Self { unscaled, scale });
        }
        if let Some(value) = unscaled.as_i128() {
            return Ok(Self::from_small(value, scale));
        }
        let zeros = unscaled
            .with_bigint(|big| big.trailing_decimal_zeros_using(storage))?
            .min(u64::from(scale));
        if zeros == 0 {
            return Ok(Self { unscaled, scale });
        }
        let quotient = unscaled
            .with_bigint(|big| big.div_rem_pow10_using(zeros, storage))?
            .0;
        Ok(Self {
            unscaled: Integer::from_bigint(quotient),
            scale: scale - u32::try_from(zeros).expect("bounded by the original scale"),
        })
    }

    /// The integer `value` as a decimal.
    #[must_use]
    pub const fn from_integer(value: Integer) -> Self {
        Self {
            unscaled: value,
            scale: 0,
        }
    }

    /// Construct exact seconds from the temporal reader's inline components.
    pub(crate) fn from_parts(mantissa: i128, scale: u8) -> Self {
        Self::new(Integer::from_i128(mantissa), u32::from(scale))
    }

    /// The canonical coefficient: the value is `unscaled × 10^-scale`.
    #[must_use]
    pub const fn unscaled(&self) -> &Integer {
        &self.unscaled
    }

    /// Add with fallible native alignment and result destinations.
    /// # Errors
    /// Returns checked native storage refusal without a rounded fallback.
    pub fn try_add_fallible(&self, rhs: &Self) -> Result<Self, crate::bigint::LimbScratchError> {
        self.add_using(rhs, &crate::bigint::scratch::Fallible)
    }

    /// Subtract with fallible native alignment and result destinations.
    /// # Errors
    /// Returns checked native storage refusal without an infallible fallback.
    pub fn try_sub_fallible(&self, rhs: &Self) -> Result<Self, crate::bigint::LimbScratchError> {
        self.sub_using(rhs, &crate::bigint::scratch::Fallible)
    }

    /// Add using staged checked native allocation admission.
    /// The callback covers only new live payload; input owners stay admitted.
    /// # Errors
    /// Returns admission or physical storage refusal before allocation.
    pub fn try_add_admitted(
        &self,
        rhs: &Self,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        self.add_admitted_using(rhs, &crate::bigint::scratch::Fallible, admit)
    }

    /// Subtract using staged checked native allocation admission.
    /// # Errors
    /// Returns admission or physical storage refusal before allocation.
    pub fn try_sub_admitted(
        &self,
        rhs: &Self,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        self.sub_admitted_using(rhs, &crate::bigint::scratch::Fallible, admit)
    }

    fn add_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        self.add_admitted_using(rhs, storage, &mut |_| Ok(()))
    }

    fn sub_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        self.sub_admitted_using(rhs, storage, &mut |_| Ok(()))
    }

    fn add_admitted_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        add_parts_admitted_using(
            &self.unscaled,
            self.scale,
            &rhs.unscaled,
            rhs.scale,
            storage,
            admit,
        )
    }

    fn sub_admitted_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        sub_parts_admitted_using(
            &self.unscaled,
            self.scale,
            &rhs.unscaled,
            rhs.scale,
            storage,
            admit,
        )
    }

    pub(crate) fn copy_using(
        &self,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        Ok(Self {
            unscaled: self.unscaled.copy_using(storage)?,
            scale: self.scale,
        })
    }

    pub(crate) fn neg_using(
        &self,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        Ok(Self {
            unscaled: self.unscaled.neg_using(storage)?,
            scale: self.scale,
        })
    }

    /// Copy through fallible native destinations for an actual by-value promotion.
    /// # Errors
    /// Refuses physical storage rather than cloning unpriced owned limbs.
    pub fn try_copy(&self) -> Result<Self, crate::bigint::LimbScratchError> {
        self.copy_using(&crate::bigint::scratch::Fallible)
    }

    /// Copy the exact coefficient into its original preparation account.
    /// Publish the result with [`Self::publish_detached`] before shared escape.
    ///
    /// # Errors
    /// Preserves native admission, layout and allocator refusal.
    pub fn detached_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<Self, purrdf_lex::allocation::StorageError> {
        Ok(Self {
            unscaled: self.unscaled.detached_with_memory(memory)?,
            scale: self.scale,
        })
    }

    /// Publish the copied coefficient under its original immutable lease.
    ///
    /// # Errors
    /// Returns native shared-control refusal without changing the decimal law.
    pub fn publish_detached(
        &mut self,
        original: &purrdf_lex::allocation::SharedOwned<()>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        self.unscaled.publish_detached(original)
    }

    /// Absolute value through fallible native destinations.
    /// # Errors
    /// Refuses physical storage without changing the rounding/value law.
    pub fn try_abs(&self) -> Result<Self, crate::bigint::LimbScratchError> {
        if self.is_negative() {
            self.try_neg()
        } else {
            self.try_copy()
        }
    }

    /// Negate through fallible native destinations.
    /// # Errors
    /// Returns physical storage refusal without cloning owned coefficient limbs.
    pub fn try_neg(&self) -> Result<Self, crate::bigint::LimbScratchError> {
        self.neg_using(&crate::bigint::scratch::Fallible)
    }

    /// The canonical scale: the number of fractional digits of the canonical
    /// lexical form.
    #[must_use]
    pub const fn scale(&self) -> u32 {
        self.scale
    }

    /// Whether the value is zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.unscaled.is_zero()
    }

    /// Whether the value is strictly negative.
    #[must_use]
    pub fn is_negative(&self) -> bool {
        self.unscaled.is_negative()
    }

    /// `-1`, `0` or `1` by the sign of the value.
    #[must_use]
    pub fn signum(&self) -> i32 {
        self.unscaled.signum()
    }

    /// Whether the value is an integer.
    #[must_use]
    pub const fn is_integer(&self) -> bool {
        self.scale == 0
    }

    /// Checked physical rendering layout independent of governor saturation.
    /// # Errors
    /// Refuses address-space overflow before conversion or output allocation.
    pub fn render_layout(
        &self,
    ) -> Result<cost::NumericRenderLayout, crate::bigint::LimbScratchError> {
        self.unscaled.render_layout(self.scale)
    }

    /// Prepare decimal groups without coefficient text or a magnitude clone.
    /// # Errors
    /// Distinguishes physical native storage refusal from numerical errors.
    #[inline]
    pub fn prepare_text(&self) -> Result<PreparedDecimalText, crate::bigint::LimbScratchError> {
        PreparedDecimalText::from_digits(self.unscaled.prepare_decimal_digits()?, self.scale)
    }

    /// The XSD 1.1 canonical `xsd:decimal` lexical form (§3.3.3.1, §E.1
    /// `decimalCanonicalMap`): an integer value has no decimal point
    /// (`"3"`, `"-2"`, `"0"`); any
    /// other keeps exactly its significant fractional digits (`"2.5"`, `"-0.025"`).
    #[must_use]
    #[inline]
    pub fn canonical_lexical(&self) -> String {
        let prepared = self.prepare_text().expect("native decimal text storage");
        let mut text = String::with_capacity(prepared.len());
        prepared
            .write_to(&mut text)
            .expect("the exact decimal destination fits the prepared text");
        text
    }

    /// The exact value of a finite `f64`: every binary floating-point value is a
    /// finite decimal (`2^-k = 5^k / 10^k`), so this never rounds. `-0.0` is zero.
    ///
    /// # Errors
    ///
    /// [`ExactError::NotFinite`] (`err:FOCA0002`) for `NaN` and the infinities.
    pub fn from_f64(value: f64) -> Result<Self, ExactError> {
        Self::from_binary(decompose_f64(value).ok_or(ExactError::NotFinite)?)
    }

    /// The exact value of a finite `f32`; see [`Self::from_f64`].
    ///
    /// # Errors
    ///
    /// [`ExactError::NotFinite`] (`err:FOCA0002`) for `NaN` and the infinities.
    pub fn from_f32(value: f32) -> Result<Self, ExactError> {
        Self::from_binary(decompose_f32(value).ok_or(ExactError::NotFinite)?)
    }

    fn from_binary(value: (bool, u64, i32)) -> Result<Self, ExactError> {
        Self::from_binary_admitted_using(value, &crate::bigint::scratch::Unbounded, &mut |_| Ok(()))
            .map_err(|error| error.into_value_error().expect("unbounded integer storage"))
    }

    /// The exact decimal of a finite double with staged native admission.
    /// # Errors
    /// Keeps non-finite value failure separate from admission/allocation refusal.
    pub fn try_from_f64_admitted(
        value: f64,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        Self::from_binary_admitted_using(
            decompose_f64(value).ok_or(ExactError::NotFinite)?,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// The exact decimal of a finite float, without decimal-text promotion.
    /// # Errors
    /// Keeps non-finite value failure separate from admission/allocation refusal.
    pub fn try_from_f32_admitted(
        value: f32,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        Self::from_binary_admitted_using(
            decompose_f32(value).ok_or(ExactError::NotFinite)?,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// The exact mathematical value `(-1)^negative × significand × 2^exponent`.
    /// No floating-point rounding is involved, including below the least IEEE subnormal.
    /// A zero significand yields canonical zero regardless of the sign.
    /// Admission precedes every new coefficient/normalization destination; the caller
    /// retains the granted storage with the result.
    ///
    /// An explicitly unbounded caller can admit every layout:
    /// ```
    /// use purrdf_xsd::exact::Decimal;
    /// let value = Decimal::try_from_dyadic_admitted(false, 3, -1, &mut |_| Ok(()))?;
    /// assert_eq!(value.canonical_lexical(), "1.5");
    /// # Ok::<(), purrdf_xsd::exact::ExactOperationError>(())
    /// ```
    ///
    /// # Errors
    /// Preserves native checked layout, admission and allocator failures separately
    /// from exact value-space failures. No partial numeric value is returned.
    pub fn try_from_dyadic_admitted(
        negative: bool,
        significand: u64,
        exponent: i32,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        Self::from_binary_admitted_using(
            (negative, significand, exponent),
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    fn from_binary_admitted_using(
        (negative, significand, exponent): (bool, u64, i32),
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        if significand == 0 {
            return Ok(Self::ZERO);
        }
        let bits = u64::from(significand.ilog2()) + 1;
        let layout = if exponent >= 0 {
            cost::binary_shift_layout(bits, exponent.unsigned_abs(), 0)?
        } else {
            cost::pow5_layout(bits, exponent.unsigned_abs(), 0)?
        };
        admit(layout)?;
        let signed = if negative {
            -i128::from(significand)
        } else {
            i128::from(significand)
        };
        let (unscaled, scale) = BigInt::from_binary_using(signed, exponent, storage)?;
        let unscaled = Integer::from_bigint(unscaled);
        admit(cost::normalize_layout(&unscaled, scale)?)?;
        Ok(Self::new_using(unscaled, scale, storage)?)
    }

    /// The correctly rounded `f64` (to nearest, ties to even, subnormals
    /// included; `±∞` past the largest finite value) — the `xs:decimal` to
    /// `xs:double` cast, rounded once at any scale. A negative value that rounds
    /// to zero is `-0.0`.
    #[must_use]
    #[inline]
    pub fn to_f64(&self) -> f64 {
        if let Some(value) = self.unscaled.as_i128()
            && self.scale <= MAX_I128_POW10
        {
            let scale = u8::try_from(self.scale).expect("at most 38");
            return crate::decimal_float::decimal_to_f64(value, scale);
        }
        // Past the format's range the answer is read off the leading-digit
        // position, so a long fraction never forms its `10^scale`.
        match self.beyond(cost::F64_DECIMAL_EXPONENTS) {
            Some(Ordering::Greater) => return self.signed(f64::INFINITY),
            Some(_) => return self.signed(0.0),
            None => {}
        }
        self.ratio_to_f64()
    }

    /// Keep ratio conversion's register frame after the inline and range gates.
    #[cold]
    fn ratio_to_f64(&self) -> f64 {
        let bits = self.ratio_bits(&BINARY64);
        f64::from_bits(bits)
    }

    /// `Greater` when the value's magnitude is past `(overflow, underflow)`'s
    /// overflow exponent, `Less` when it is below the underflow one, `None`
    /// otherwise (zero included).
    fn beyond(&self, (overflow, underflow): (i64, i64)) -> Option<Ordering> {
        if self.is_zero() {
            return None;
        }
        let shape = self.shape();
        let exponent = shape.magnitude_exponent();
        let minimum = if shape.digits_exact {
            exponent
        } else {
            i64::try_from(cost::minimum_digits_for_bits(self.unscaled.binary_bits()))
                .unwrap_or(i64::MAX / 4)
                - i64::from(self.scale)
        };
        if minimum >= overflow {
            Some(Ordering::Greater)
        } else if exponent <= underflow {
            Some(Ordering::Less)
        } else {
            None
        }
    }

    /// `magnitude` with the value's sign.
    fn signed<F: Neg<Output = F>>(&self, magnitude: F) -> F {
        if self.is_negative() {
            -magnitude
        } else {
            magnitude
        }
    }

    /// The correctly rounded `f32`, rounded once (never through `f64`).
    #[must_use]
    pub fn to_f32(&self) -> f32 {
        if let Some(value) = self.unscaled.as_i128()
            && self.scale <= MAX_I128_POW10
        {
            let scale = u8::try_from(self.scale).expect("at most 38");
            return crate::decimal_float::decimal_to_f32(value, scale);
        }
        match self.beyond(cost::F32_DECIMAL_EXPONENTS) {
            Some(Ordering::Greater) => return self.signed(f32::INFINITY),
            Some(_) => return self.signed(0.0),
            None => {}
        }
        let bits = self.ratio_bits(&BINARY32);
        f32::from_bits(u32::try_from(bits).expect("a binary32 pattern"))
    }

    fn ratio_bits(&self, format: &super::binary::Format) -> u64 {
        self.ratio_bits_admitted_using(format, &crate::bigint::scratch::Unbounded, &mut |_| Ok(()))
            .expect("unbounded integer storage")
    }

    /// Round directly to double precision with admission before native conversion.
    /// # Errors
    /// Returns physical admission/allocation refusal without changing IEEE results.
    pub fn try_to_f64_admitted(
        &self,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<f64, crate::bigint::LimbScratchError> {
        if let Some(value) = self.unscaled.as_i128()
            && self.scale <= MAX_I128_POW10
        {
            return Ok(crate::decimal_float::decimal_to_f64(
                value,
                u8::try_from(self.scale).expect("at most 38"),
            ));
        }
        match self.beyond(cost::F64_DECIMAL_EXPONENTS) {
            Some(Ordering::Greater) => return Ok(self.signed(f64::INFINITY)),
            Some(_) => return Ok(self.signed(0.0)),
            None => {}
        }
        self.ratio_bits_admitted_using(&BINARY64, &crate::bigint::scratch::Fallible, admit)
            .map(f64::from_bits)
    }

    /// Round directly to single precision with admission before native conversion.
    /// # Errors
    /// Returns physical admission/allocation refusal without double rounding.
    pub fn try_to_f32_admitted(
        &self,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<f32, crate::bigint::LimbScratchError> {
        if let Some(value) = self.unscaled.as_i128()
            && self.scale <= MAX_I128_POW10
        {
            return Ok(crate::decimal_float::decimal_to_f32(
                value,
                u8::try_from(self.scale).expect("at most 38"),
            ));
        }
        match self.beyond(cost::F32_DECIMAL_EXPONENTS) {
            Some(Ordering::Greater) => return Ok(self.signed(f32::INFINITY)),
            Some(_) => return Ok(self.signed(0.0)),
            None => {}
        }
        self.ratio_bits_admitted_using(&BINARY32, &crate::bigint::scratch::Fallible, admit)
            .map(|bits| f32::from_bits(u32::try_from(bits).expect("binary32 bits")))
    }

    fn ratio_bits_admitted_using(
        &self,
        format: &super::binary::Format,
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<u64, crate::bigint::LimbScratchError> {
        admit(cost::power_of_ten_layout(u64::from(self.scale))?)?;
        let denominator = BigInt::pow10_using(self.scale, storage)?;
        let live = denominator.allocated_bytes();
        self.unscaled.with_bigint(|numerator| {
            super::binary::round_ratio_admitted_using(
                self.is_negative(),
                numerator,
                &denominator,
                format,
                storage,
                &mut |layout| admit(layout.with_live(live)?),
            )
        })
    }

    /// The exact value of a bounded [`crate::numeric::Decimal`].
    #[must_use]
    pub(crate) fn from_bounded(value: &BoundedDecimal) -> Self {
        Self::new(
            Integer::from_i128(value.mantissa()),
            u32::from(value.scale()),
        )
    }

    /// Internal machine-word fast path. Public decimal values never narrow.
    pub(crate) fn to_bounded(&self) -> Option<BoundedDecimal> {
        if self.scale > BOUNDED_MAX_SCALE {
            return None;
        }
        let mantissa = self.unscaled.as_i128()?;
        let scale = u8::try_from(self.scale).expect("at most 18");
        Some(BoundedDecimal::from_parts(mantissa, scale))
    }

    /// The value with its fractional part discarded — the `xs:decimal` to
    /// `xs:integer` cast, of any magnitude.
    #[must_use]
    pub fn to_integer_truncated(&self) -> Integer {
        if self.scale == 0 {
            return self.unscaled.clone();
        }
        self.round_to_integer(Rounding::TowardZero)
    }

    /// The value rounded to an integer in direction `rounding` (`fn:floor` is
    /// [`Rounding::Floor`], `fn:ceiling` [`Rounding::Ceiling`], `fn:round`
    /// [`Rounding::HalfCeiling`]).
    #[must_use]
    pub fn round_to_integer(&self, rounding: Rounding) -> Integer {
        self.round(0, rounding).unscaled
    }

    /// The value rounded to `precision` fractional digits in direction `rounding`
    /// — `fn:round($v, $precision)` with [`Rounding::HalfCeiling`],
    /// `fn:round-half-to-even` with [`Rounding::HalfEven`]. A negative precision
    /// rounds to a multiple of `10^-precision`, as XPath F&O 3.1 defines.
    #[must_use]
    pub fn round(&self, precision: i32, rounding: Rounding) -> Self {
        self.round_admitted_using(
            precision,
            rounding,
            &crate::bigint::scratch::Unbounded,
            &mut |_| Ok(()),
        )
        .expect("unbounded integer storage")
    }

    /// Round through the existing coefficient/division law with native admission.
    /// # Errors
    /// Returns admission/allocation refusal before conversion, power or output.
    pub fn try_round_admitted(
        &self,
        precision: i32,
        rounding: Rounding,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        self.round_admitted_using(
            precision,
            rounding,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// Truncate toward zero for the integer cast, with native destinations admitted.
    /// # Errors
    /// Returns admission/allocation refusal before any owned coefficient copy.
    pub fn try_to_integer_truncated_admitted(
        &self,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Integer, crate::bigint::LimbScratchError> {
        self.try_round_admitted(0, Rounding::TowardZero, admit)
            .map(|value| value.unscaled)
    }

    fn round_admitted_using(
        &self,
        precision: i32,
        rounding: Rounding,
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        let precision_wide = i64::from(precision);
        let scale = i64::from(self.scale);
        if precision_wide >= scale {
            let bytes = cost::live_integer_bytes(&[&self.unscaled])?;
            admit(cost::NumericOperationLayout::bytes(bytes, bytes)?)?;
            return self.copy_using(storage);
        }
        let negative = self.is_negative();
        let discarded_digits = (scale - precision_wide).unsigned_abs();
        let (kept, increment) = discard_digits_admitted_using(
            &self.unscaled,
            discarded_digits,
            rounding,
            negative,
            storage,
            admit,
        )?;
        let kept = if increment {
            let op = if negative {
                cost::IntegerOperation::Subtract
            } else {
                cost::IntegerOperation::Add
            };
            let live = cost::live_integer_bytes(&[&kept])?;
            admit(kept.operation_layout(&Integer::ONE, op)?.with_live(live)?)?;
            if negative {
                kept.sub_using(&Integer::ONE, storage)?
            } else {
                kept.add_using(&Integer::ONE, storage)?
            }
        } else {
            kept
        };
        if precision >= 0 {
            admit(cost::normalize_layout(&kept, precision.unsigned_abs())?)?;
            Self::new_using(kept, precision.unsigned_abs(), storage)
        } else {
            let live = cost::live_integer_bytes(&[&kept])?;
            admit(cost::scale_up_layout(&kept, precision.unsigned_abs())?.with_live(live)?)?;
            let result = scale_up_using(&kept, precision.unsigned_abs(), storage)?;
            drop(kept);
            Self::new_using(result, 0, storage)
        }
    }

    /// `self × rhs`, exactly.
    ///
    /// # Errors
    ///
    /// [`ExactError::ScaleOverflow`] when the product's scale would pass
    /// `u32::MAX` digits.
    #[inline]
    pub fn try_mul(&self, rhs: &Self) -> Result<Self, ExactError> {
        self.mul_using(rhs, &crate::bigint::scratch::Unbounded)
            .map_err(|error| error.into_value_error().expect("unbounded integer storage"))
    }

    /// Multiply with fallible destinations while preserving the scale law.
    /// # Errors
    /// Distinguishes scale overflow from physical destination refusal.
    pub fn try_mul_fallible(&self, rhs: &Self) -> Result<Self, super::ExactOperationError> {
        self.mul_using(rhs, &crate::bigint::scratch::Fallible)
    }

    pub(crate) fn mul_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, super::ExactOperationError> {
        self.mul_admitted_using(rhs, storage, &mut |_| Ok(()))
    }

    /// Multiply using the existing exact kernel and staged result normalization.
    /// # Errors
    /// Distinguishes scale overflow from admission or physical storage refusal.
    pub fn try_mul_admitted(
        &self,
        rhs: &Self,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        self.mul_admitted_using(rhs, &crate::bigint::scratch::Fallible, admit)
    }

    fn mul_admitted_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        mul_parts_admitted_using(
            &self.unscaled,
            self.scale,
            &rhs.unscaled,
            rhs.scale,
            storage,
            admit,
        )
    }

    /// The canonical decimal `value × 10^-scale` for an inline coefficient: no
    /// trailing zero to strip is the common case, decided without division.
    #[inline]
    fn from_small(value: i128, scale: u32) -> Self {
        if value == 0 {
            return Self::ZERO;
        }
        let has_trailing_zero = divide_by_ten_exact(value.unsigned_abs()).is_some();
        if scale == 0 || !has_trailing_zero {
            return Self {
                unscaled: Integer::from_i128(value),
                scale,
            };
        }
        let (value, scale) = Self::normalize_small(value, scale);
        Self {
            unscaled: Integer::from_i128(value),
            scale,
        }
    }

    // Strip inline coefficients without constructing an owned Integer for the
    // generic spilled canonicalizer and carrying its larger temporary frame.
    #[cold]
    fn normalize_small(value: i128, scale: u32) -> (i128, u32) {
        let negative = value < 0;
        let (magnitude, stripped) = strip_zeros(value.unsigned_abs(), scale);
        let magnitude = i128::try_from(magnitude).unwrap_or(i128::MIN);
        // Only i128::MIN's magnitude fails the conversion, and it is
        // stripped of nothing (it is not a multiple of ten).
        let value = if negative && magnitude != i128::MIN {
            -magnitude
        } else {
            magnitude
        };
        (value, scale - stripped)
    }

    /// `op:numeric-divide`: `self ÷ rhs` under `policy` — see [`DivisionPolicy`].
    ///
    /// # Errors
    ///
    /// [`ExactError::DivisionByZero`] (`err:FOAR0001`) for a zero divisor;
    /// [`ExactError::NonTerminating`] under [`DivisionPolicy::Exact`] for a
    /// quotient with no finite expansion; [`ExactError::ScaleOverflow`] for a
    /// quotient scale past `u32::MAX`.
    #[allow(
        clippy::inline_always,
        reason = "measured caller policy specialization must eliminate the public result boundary"
    )]
    #[inline(always)]
    pub fn div(&self, rhs: &Self, policy: DivisionPolicy) -> Result<Self, ExactError> {
        self.div_using(rhs, policy, &crate::bigint::scratch::Unbounded)
            .map_err(|error| error.into_value_error().expect("unbounded integer storage"))
    }

    /// Exact division with staged physical admission of the actual reduced
    /// coefficient and final exponent; avoids pricing an unreduced worst case.
    /// The callback retains an owned frame and adds its own control headers.
    /// # Errors
    /// Preserves value-space errors and physical admission/storage refusal.
    pub fn try_div_exact_admitted(
        &self,
        rhs: &Self,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        if rhs.is_zero() {
            return Err(ExactError::DivisionByZero.into());
        }
        if self.is_zero() {
            return Ok(Self::ZERO);
        }
        admit(cost::decimal_exact_initial_layout(
            self.limb_len(),
            rhs.limb_len(),
        )?)?;
        // Preserve the exact-attempt admission boundary before deciding whether
        // machine arithmetic can avoid the general integer scratch.
        match self.div_exact_small(rhs) {
            Some(SmallQuotient::Exact(quotient)) => return Ok(quotient),
            Some(SmallQuotient::NonTerminating) => {
                return Err(ExactError::NonTerminating.into());
            }
            None => {}
        }
        self.div_exact_admitted_using(rhs, &crate::bigint::scratch::Fallible, admit)
    }

    /// Divide through the same native rounded/exact algorithms with fallible storage.
    /// # Errors
    /// Keeps domain/scale errors separate from actual allocation refusal.
    pub fn try_div_fallible(
        &self,
        rhs: &Self,
        policy: DivisionPolicy,
    ) -> Result<Self, super::ExactOperationError> {
        self.div_using(rhs, policy, &crate::bigint::scratch::Fallible)
    }

    /// Rounded or exact division with checked native admission at each live phase.
    /// # Errors
    /// Preserves all value-space refusals; admission and allocation stay operational.
    pub fn try_div_admitted(
        &self,
        rhs: &Self,
        policy: DivisionPolicy,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        if rhs.is_zero() {
            return Err(ExactError::DivisionByZero.into());
        }
        if self.is_zero() {
            return Ok(Self::ZERO);
        }
        match policy {
            DivisionPolicy::Exact => self.try_div_exact_admitted(rhs, admit),
            DivisionPolicy::Scale { scale, rounding } => self.div_rounded_admitted_using(
                rhs,
                scale,
                rounding,
                &crate::bigint::scratch::Fallible,
                admit,
            ),
            DivisionPolicy::ExactOrScale { scale, rounding } => {
                match self.try_div_exact_admitted(rhs, admit) {
                    Err(super::ExactOperationError::Value(ExactError::NonTerminating)) => self
                        .div_rounded_admitted_using(
                            rhs,
                            scale,
                            rounding,
                            &crate::bigint::scratch::Fallible,
                            admit,
                        ),
                    result => result,
                }
            }
        }
    }

    #[allow(
        clippy::inline_always,
        reason = "measured constant division policies must specialize before arithmetic dispatch"
    )]
    #[inline(always)]
    fn div_using(
        &self,
        rhs: &Self,
        policy: DivisionPolicy,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, super::ExactOperationError> {
        if rhs.is_zero() {
            return Err(ExactError::DivisionByZero.into());
        }
        if self.is_zero() {
            return Ok(Self::ZERO);
        }
        match policy {
            DivisionPolicy::Scale { scale, rounding } => {
                self.div_rounded_using(rhs, scale, rounding, storage)
            }
            DivisionPolicy::Exact => match self.div_exact_small(rhs) {
                Some(SmallQuotient::Exact(quotient)) => Ok(quotient),
                Some(SmallQuotient::NonTerminating) => Err(ExactError::NonTerminating.into()),
                None => self.div_exact_using(rhs, storage),
            },
            DivisionPolicy::ExactOrScale { scale, rounding } => {
                let exact = match self.div_exact_small(rhs) {
                    Some(SmallQuotient::Exact(quotient)) => return Ok(quotient),
                    Some(SmallQuotient::NonTerminating) => Err(ExactError::NonTerminating.into()),
                    None => self.div_exact_using(rhs, storage),
                };
                match exact {
                    Err(super::ExactOperationError::Value(ExactError::NonTerminating)) => {
                        self.div_rounded_using(rhs, scale, rounding, storage)
                    }
                    result => result,
                }
            }
        }
    }

    /// Resolve a machine-word exact quotient before allocating general integer
    /// scratch. A quotient outside the word range still takes the general path.
    fn div_exact_small(&self, rhs: &Self) -> Option<SmallQuotient> {
        let a = self.unscaled.as_i128()?.unsigned_abs();
        let b = rhs.unscaled.as_i128()?.unsigned_abs();
        let twos = b.trailing_zeros();
        let mut rest = b >> twos;
        let mut fives = 0_u32;
        while rest % 5 == 0 {
            rest /= 5;
            fives += 1;
        }
        if a % rest != 0 {
            return Some(SmallQuotient::NonTerminating);
        }
        self.finish_exact_small(rhs, a / rest, twos, fives)
            .map(SmallQuotient::Exact)
    }

    // Repeating quotients return before creating the coefficient and
    // normalization frame.
    #[inline(never)]
    fn finish_exact_small(
        &self,
        rhs: &Self,
        quotient: u128,
        twos: u32,
        fives: u32,
    ) -> Option<Self> {
        let k = twos.max(fives);
        // Only one factor can be missing. If the exponents already match,
        // no coefficient scaling is needed at all.
        let coefficient = match twos.cmp(&fives) {
            Ordering::Equal => quotient,
            Ordering::Less => quotient.checked_mul(1_u128.checked_shl(fives - twos)?)?,
            Ordering::Greater => quotient.checked_mul(5_u128.checked_pow(twos - fives)?)?,
        };
        let exponent = i64::from(rhs.scale) - i64::from(self.scale) - i64::from(k);
        let (coefficient, scale) = if exponent >= 0 {
            let up = usize::try_from(exponent).ok()?;
            (coefficient.checked_mul(*POW10.get(up)?)?, 0)
        } else {
            (coefficient, u32::try_from(-exponent).ok()?)
        };
        let negative = self.is_negative() != rhs.is_negative();
        let signed = if negative {
            0_i128.checked_sub_unsigned(coefficient)?
        } else {
            i128::try_from(coefficient).ok()?
        };
        Some(Self::new(Integer::from_i128(signed), scale))
    }

    /// The quotient rounded to `scale` digits: with the operands
    /// `a·10^-sa` and `b·10^-sb`, the coefficient is
    /// `round(a · 10^(scale + sb − sa) / b)`.
    #[allow(
        clippy::inline_always,
        reason = "measured explicit rounding must stay constant across this storage delegate"
    )]
    #[inline(always)]
    fn div_rounded_using(
        &self,
        rhs: &Self,
        scale: u32,
        rounding: Rounding,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, super::ExactOperationError> {
        self.div_rounded_admitted_using(rhs, scale, rounding, storage, &mut |_| Ok(()))
    }

    #[allow(
        clippy::inline_always,
        reason = "measured rounding must reach the small quotient without dynamic forwarding"
    )]
    #[inline(always)]
    fn div_rounded_admitted_using(
        &self,
        rhs: &Self,
        scale: u32,
        rounding: Rounding,
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        div_rounded_parts_admitted_using(
            (&self.unscaled, self.scale),
            (&rhs.unscaled, rhs.scale),
            scale,
            rounding,
            storage,
            admit,
        )
    }

    /// The exact quotient, or [`ExactError::NonTerminating`]. With
    /// `g = gcd(a, b)` and `b / g = 2^x · 5^y · r`, the quotient terminates exactly
    /// when `r = 1`, and then `a/b = (a/g) · 2^(k−x) · 5^(k−y) / 10^k` with
    /// `k = max(x, y)`.
    fn div_exact_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, super::ExactOperationError> {
        self.div_exact_admitted_using(rhs, storage, &mut |_| Ok(()))
    }

    fn div_exact_admitted_using(
        &self,
        rhs: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        div_exact_parts_admitted_using(
            &self.unscaled,
            self.scale,
            &rhs.unscaled,
            rhs.scale,
            storage,
            admit,
        )
    }

    /// The shared total order with every new magnitude in caller-owned storage.
    pub(crate) fn cmp_using(
        &self,
        other: &Self,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Ordering, crate::bigint::LimbScratchError> {
        cmp_parts_admitted_using(
            &self.unscaled,
            self.scale,
            &other.unscaled,
            other.scale,
            storage,
            &mut |_| Ok(()),
        )
    }

    pub(crate) fn round_to_integer_using(
        &self,
        rounding: Rounding,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Integer, crate::bigint::LimbScratchError> {
        self.round_admitted_using(0, rounding, storage, &mut |_| Ok(()))
            .map(|value| value.unscaled)
    }

    // ----- resource governance ---------------------------------------------

    /// The coefficient's size in binary `u64` limbs.
    #[must_use]
    pub fn limb_len(&self) -> u64 {
        self.unscaled.limb_len()
    }

    /// Heap bytes the value holds.
    #[must_use]
    pub fn heap_bytes(&self) -> u64 {
        self.unscaled.heap_bytes()
    }

    /// The value's size, read without touching its digits.
    pub(crate) fn shape(&self) -> cost::Shape {
        match self.unscaled.as_i128() {
            Some(value) => cost::Shape::of_i128(value, u64::from(self.scale)),
            None => {
                let mut shape = self.unscaled.shape();
                shape.scale = u64::from(self.scale);
                shape
            }
        }
    }

    /// The cost of `self + rhs` or `self − rhs`: the coefficient with the smaller
    /// scale is shifted up to the larger one first.
    #[must_use]
    pub fn add_cost(&self, rhs: &Self) -> Cost {
        cost::decimal_add(self.shape(), rhs.shape())
    }

    /// The cost of comparing `self` with `rhs` (`Ord`): constant when the signs or
    /// the leading-digit positions differ, and an alignment no longer than the
    /// longer coefficient otherwise.
    #[must_use]
    pub fn cmp_cost(&self, rhs: &Self) -> Cost {
        cost::decimal_cmp(self.shape(), rhs.shape())
    }

    /// The cost of [`Self::try_mul`]: the coefficient product and its canonical
    /// form. The product's scale is the sum of the operands', so what it costs to
    /// render grows with the scales even when the coefficients stay short; that is
    /// [`Self::render_cost`] of the result, which a caller that renders it charges
    /// too.
    #[must_use]
    pub fn mul_cost(&self, rhs: &Self) -> Cost {
        cost::decimal_mul(self.shape(), rhs.shape())
    }

    /// The cost of negation, the absolute value or [`Self::round_to_integer`].
    #[must_use]
    pub fn unary_cost(&self) -> Cost {
        cost::decimal_unary(self.shape())
    }

    /// The cost of [`Self::cmp_f64`].
    #[must_use]
    pub fn cmp_f64_cost(&self) -> Cost {
        cost::decimal_cmp_f64(self.shape())
    }

    /// The cost of [`Self::div`] under `policy`.
    #[must_use]
    pub fn div_cost(&self, rhs: &Self, policy: DivisionPolicy) -> Cost {
        cost::decimal_div(self.shape(), rhs.shape(), policy)
    }

    /// The cost of [`Self::round`] (and the integer roundings).
    #[must_use]
    pub fn round_cost(&self, precision: i32) -> Cost {
        let limbs = self.limb_len();
        if i64::from(precision) >= i64::from(self.scale) {
            return Cost::new(limbs, cost::limb_bytes(limbs));
        }
        let shape = self.shape();
        // Excess fractional padding is discarded without constructing its power
        // of ten. Only the coefficient's digits can participate in a division.
        let drop = (i64::from(self.scale) - i64::from(precision))
            .unsigned_abs()
            .min(shape.digits);
        let conversion = cost::coefficient_conversion(shape);
        let up = if precision < 0 {
            u64::from(precision.unsigned_abs())
        } else {
            0
        };
        conversion
            .saturating_add(conversion)
            .saturating_add(conversion)
            .saturating_add(cost::shift10(0, drop))
            .saturating_add(cost::div(
                limbs,
                cost::limbs_for_digits(drop).saturating_add(1),
            ))
            .saturating_add(cost::decimal_unary(shape))
            .saturating_add(cost::shift10(limbs, up))
    }

    /// The cost of [`Self::to_f64`] / [`Self::to_f32`]: constant past the format's
    /// range, otherwise forming `10^scale` and one division whose quotient is at
    /// most five limbs.
    #[must_use]
    pub fn to_float_cost(&self) -> Cost {
        cost::decimal_to_float(self.shape())
    }

    /// The cost of rendering this value as a computed decimal
    /// ([`PreparedDecimalText::with_required_point`]): [`Self::render_cost`] with
    /// the two bytes of `.0` a whole value carries.
    #[must_use]
    pub fn computed_render_cost(&self) -> Cost {
        cost::render_shape_spelled(self.shape(), if self.scale == 0 { 2 } else { 0 })
    }

    /// The cost of rendering [`Self::canonical_lexical`]: every byte of the text,
    /// the leading zeros of a long fraction included.
    #[must_use]
    pub fn render_cost(&self) -> Cost {
        cost::render_shape(self.shape())
    }

    /// Compare canonical decimal parts by the existing exact leading-position law.
    /// Borrowing the coefficient avoids numeric promotion copies.
    /// # Errors
    /// Returns physical admission/allocation refusal before conversion or alignment.
    pub fn try_cmp_parts_admitted(
        left: &Integer,
        left_scale: u32,
        right: &Integer,
        right_scale: u32,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Ordering, crate::bigint::LimbScratchError> {
        cmp_parts_admitted_using(
            left,
            left_scale,
            right,
            right_scale,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// Exact comparison with a finite/infinite IEEE value through admitted native work.
    /// # Errors
    /// Returns physical admission/allocation refusal, distinct from NaN incomparability.
    pub fn try_cmp_f64_admitted(
        &self,
        value: f64,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Option<Ordering>, crate::bigint::LimbScratchError> {
        cmp_scaled_f64_admitted_using(
            &self.unscaled,
            self.scale,
            value,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// Add two borrowed decimal coefficients without an owned promotion copy.
    /// # Errors
    /// Returns checked admission or native destination refusal.
    pub fn try_add_parts_admitted(
        left: &Integer,
        ls: u32,
        right: &Integer,
        rs: u32,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        add_parts_admitted_using(
            left,
            ls,
            right,
            rs,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// Subtract two borrowed decimal coefficients without an owned promotion copy.
    /// # Errors
    /// Returns checked admission or native destination refusal.
    pub fn try_sub_parts_admitted(
        left: &Integer,
        ls: u32,
        right: &Integer,
        rs: u32,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, crate::bigint::LimbScratchError> {
        sub_parts_admitted_using(
            left,
            ls,
            right,
            rs,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// Multiply two borrowed decimal coefficients without an owned promotion copy.
    /// # Errors
    /// Preserves scale overflow separately from admission/storage refusal.
    pub fn try_mul_parts_admitted(
        left: &Integer,
        ls: u32,
        right: &Integer,
        rs: u32,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        mul_parts_admitted_using(
            left,
            ls,
            right,
            rs,
            &crate::bigint::scratch::Fallible,
            admit,
        )
    }

    /// Divide borrowed decimal parts under the complete existing precision law.
    /// # Errors
    /// Preserves zero/nonterminating/scale errors separately from physical refusal.
    pub fn try_div_parts_admitted(
        left: &Integer,
        ls: u32,
        right: &Integer,
        rs: u32,
        policy: DivisionPolicy,
        admit: &mut impl FnMut(
            cost::NumericOperationLayout,
        ) -> Result<(), crate::bigint::LimbScratchError>,
    ) -> Result<Self, super::ExactOperationError> {
        if right.is_zero() {
            return Err(ExactError::DivisionByZero.into());
        }
        if left.is_zero() {
            return Ok(Self::ZERO);
        }
        match policy {
            DivisionPolicy::Scale { scale, rounding } => div_rounded_parts_admitted_using(
                (left, ls),
                (right, rs),
                scale,
                rounding,
                &crate::bigint::scratch::Fallible,
                admit,
            ),
            DivisionPolicy::Exact => {
                admit(cost::decimal_exact_initial_layout(
                    left.limb_len(),
                    right.limb_len(),
                )?)?;
                div_exact_parts_admitted_using(
                    left,
                    ls,
                    right,
                    rs,
                    &crate::bigint::scratch::Fallible,
                    admit,
                )
            }
            DivisionPolicy::ExactOrScale { scale, rounding } => {
                admit(cost::decimal_exact_initial_layout(
                    left.limb_len(),
                    right.limb_len(),
                )?)?;
                match div_exact_parts_admitted_using(
                    left,
                    ls,
                    right,
                    rs,
                    &crate::bigint::scratch::Fallible,
                    admit,
                ) {
                    Err(super::ExactOperationError::Value(ExactError::NonTerminating)) => {
                        div_rounded_parts_admitted_using(
                            (left, ls),
                            (right, rs),
                            scale,
                            rounding,
                            &crate::bigint::scratch::Fallible,
                            admit,
                        )
                    }
                    result => result,
                }
            }
        }
    }

    /// The exact order of the value against `value`; `None` only for `NaN`, and an
    /// infinity is past every decimal. The signs or the two magnitudes' leading
    /// positions decide most pairs outright; reading those positions includes
    /// binary-to-decimal base conversion. Otherwise
    /// the value's scale is within about 330 digits of its coefficient's length and
    /// both sides are scaled to integers and compared ([`Self::cmp_f64_cost`]).
    #[must_use]
    pub fn cmp_f64(&self, value: f64) -> Option<Ordering> {
        cmp_scaled_f64(&self.unscaled, self.scale, value)
    }
}

fn add_parts_admitted_using(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, crate::bigint::LimbScratchError> {
    if let Some((a, b, scale)) = aligned_small_parts(left, ls, right, rs)
        && let Some(sum) = a.checked_add(b)
    {
        return Ok(Decimal::from_small(sum, scale));
    }
    admit(aligned_parts_layout(left, ls, right, rs)?)?;
    let (a, b, scale) = aligned_parts_using(left, ls, right, rs, storage)?;
    let live = cost::live_integer_bytes(&[&a, &b])?;
    admit(
        a.operation_layout(&b, cost::IntegerOperation::Add)?
            .with_live(live)?,
    )?;
    let sum = a.add_using(&b, storage)?;
    drop(a);
    drop(b);
    admit(cost::normalize_layout(&sum, scale)?)?;
    Decimal::new_using(sum, scale, storage)
}

fn sub_parts_admitted_using(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, crate::bigint::LimbScratchError> {
    if let Some((a, b, scale)) = aligned_small_parts(left, ls, right, rs)
        && let Some(value) = a.checked_sub(b)
    {
        return Ok(Decimal::from_small(value, scale));
    }
    admit(aligned_parts_layout(left, ls, right, rs)?)?;
    let (a, b, scale) = aligned_parts_using(left, ls, right, rs, storage)?;
    let live = cost::live_integer_bytes(&[&a, &b])?;
    admit(
        a.operation_layout(&b, cost::IntegerOperation::Subtract)?
            .with_live(live)?,
    )?;
    let value = a.sub_using(&b, storage)?;
    drop(a);
    drop(b);
    admit(cost::normalize_layout(&value, scale)?)?;
    Decimal::new_using(value, scale, storage)
}

fn mul_parts_admitted_using(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, super::ExactOperationError> {
    let scale = ls.checked_add(rs).ok_or(ExactError::ScaleOverflow)?;
    if let (Some(a), Some(b)) = (left.as_i128(), right.as_i128()) {
        let product = if let (Ok(a), Ok(b)) = (i64::try_from(a), i64::try_from(b)) {
            // Widen before multiplication: every signed 64-bit product fits i128.
            Some(i128::from(a) * i128::from(b))
        } else {
            a.checked_mul(b)
        };
        if let Some(product) = product {
            return Ok(Decimal::from_small(product, scale));
        }
    }
    admit(left.operation_layout(right, cost::IntegerOperation::Multiply)?)?;
    let product = left.mul_using(right, storage)?;
    admit(cost::normalize_layout(&product, scale)?)?;
    Ok(Decimal::new_using(product, scale, storage)?)
}

#[allow(
    clippy::inline_always,
    reason = "measured small quotient specialization must avoid the general integer storage frame"
)]
#[inline(always)]
fn div_rounded_parts_admitted_using(
    left_parts: (&Integer, u32),
    right_parts: (&Integer, u32),
    scale: u32,
    rounding: Rounding,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, super::ExactOperationError> {
    let (left, ls) = left_parts;
    let (right, rs) = right_parts;
    let shift = i64::from(scale) + i64::from(rs) - i64::from(ls);
    let digits = u32::try_from(shift.unsigned_abs()).map_err(|_| ExactError::ScaleOverflow)?;
    if let Some(quotient) = div_rounded_small_parts(left, right, shift, rounding) {
        return Ok(Decimal::from_small(quotient, scale));
    }
    div_rounded_wide_parts_admitted_using(
        (left, right),
        (shift, digits, left.is_negative() != right.is_negative()),
        scale,
        rounding,
        storage,
        admit,
    )
}

// Keep general integer storage and admission state out of the machine-word frame.
#[cold]
fn div_rounded_wide_parts_admitted_using(
    operands: (&Integer, &Integer),
    alignment: (i64, u32, bool),
    scale: u32,
    rounding: Rounding,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, super::ExactOperationError> {
    let (left, right) = operands;
    let (shift, digits, negative) = alignment;
    let copied = cost::live_integer_bytes(&[left, right])?;
    admit(cost::NumericOperationLayout::bytes(copied, copied)?)?;
    let (a, b) = (left.abs_using(storage)?, right.abs_using(storage)?);
    let copied = cost::live_integer_bytes(&[&a, &b])?;
    let selected = if shift >= 0 { &a } else { &b };
    admit(cost::scale_up_layout(selected, digits)?.with_live(copied)?)?;
    let (numerator, denominator) = if shift >= 0 {
        let numerator = scale_up_using(&a, digits, storage)?;
        drop(a);
        (numerator, b)
    } else {
        let denominator = scale_up_using(&b, digits, storage)?;
        drop(b);
        (a, denominator)
    };
    let live = cost::live_integer_bytes(&[&numerator, &denominator])?;
    let quotient = round_quotient_admitted_using(
        &numerator,
        &denominator,
        rounding,
        negative,
        storage,
        &mut |layout| admit(layout.with_live(live)?),
    )?;
    drop(numerator);
    drop(denominator);
    let signed = if negative {
        quotient.negated_owned()
    } else {
        quotient
    };
    admit(cost::normalize_layout(&signed, scale)?)?;
    Ok(Decimal::new_using(signed, scale, storage)?)
}

fn div_exact_parts_admitted_using(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, super::ExactOperationError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let negative = left.is_negative() != right.is_negative();
    let (a, b) = (
        left.with_bigint(|value| value.abs_using(storage))?,
        right.with_bigint(|value| value.abs_using(storage))?,
    );
    let g = a.gcd_using(&b, storage)?;
    let reduced_a = a.div_rem_using(&g, storage)?.expect("gcd is nonzero").0;
    let reduced_b = b.div_rem_using(&g, storage)?.expect("gcd is nonzero").0;
    drop(a);
    drop(b);
    drop(g);
    let (rest, twos) = strip_factor_using(reduced_b, 2, storage)?;
    let (rest, fives) = strip_factor_using(rest, 5, storage)?;
    if rest != BigInt::one() {
        return Err(ExactError::NonTerminating.into());
    }
    drop(rest);
    let k = twos.max(fives);
    // Every previous reduction/factor temporary is gone. The actual
    // reduced numerator stays covered while its fresh shift is allocated.
    admit(cost::binary_shift_layout(
        reduced_a.bit_len(),
        k - twos,
        reduced_a.allocated_bytes(),
    )?)?;
    let shifted = reduced_a.shl_using(k - twos, storage)?;
    drop(reduced_a);
    admit(cost::pow5_layout(
        shifted.bit_len(),
        k - fives,
        shifted.allocated_bytes(),
    )?)?;
    let coefficient = shifted.mul_pow5_using(k - fives, storage)?;
    drop(shifted);
    let exponent = i64::from(rs) - i64::from(ls) - i64::from(k);
    let signed = Integer::from_bigint(coefficient.with_sign(negative));
    if exponent >= 0 {
        let up = u32::try_from(exponent).map_err(|_| ExactError::ScaleOverflow)?;
        let native = cost::scale_up_layout(&signed, up)?;
        let live = usize::try_from(signed.heap_bytes()).map_err(|_| SizeOverflow)?;
        admit(cost::NumericOperationLayout::bytes(
            live.checked_add(native.required_bytes())
                .ok_or(SizeOverflow)?,
            native.retained_bytes(),
        )?)?;
        Ok(Decimal::new_using(
            scale_up_using(&signed, up, storage)?,
            0,
            storage,
        )?)
    } else {
        let scale = u32::try_from(-exponent).map_err(|_| ExactError::ScaleOverflow)?;
        admit(cost::normalize_layout(&signed, scale)?)?;
        Ok(Decimal::new_using(signed, scale, storage)?)
    }
}

fn aligned_small_parts(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
) -> Option<(i128, i128, u32)> {
    let (a, b) = (left.as_i128()?, right.as_i128()?);
    let shift = |value: i128, digits: u32| {
        let power = i128::try_from(*POW10.get(usize::try_from(digits).ok()?)?).ok()?;
        value.checked_mul(power)
    };
    match ls.cmp(&rs) {
        Ordering::Equal => Some((a, b, ls)),
        Ordering::Less => Some((shift(a, rs - ls)?, b, rs)),
        Ordering::Greater => Some((a, shift(b, ls - rs)?, ls)),
    }
}

#[inline]
fn div_rounded_small_parts(
    left: &Integer,
    right: &Integer,
    shift: i64,
    rounding: Rounding,
) -> Option<i128> {
    let (a, b) = (left.as_i128()?, right.as_i128()?);
    let negative = (a < 0) != (b < 0);
    let (a, b) = (a.unsigned_abs(), b.unsigned_abs());
    let power = POW10.get(usize::try_from(shift.unsigned_abs()).ok()?)?;
    let (numerator, denominator) = if shift >= 0 {
        (a.checked_mul(*power)?, b)
    } else {
        (a, b.checked_mul(*power)?)
    };
    let quotient = numerator / denominator;
    let magnitude = if rounding == Rounding::TowardZero {
        quotient
    } else {
        let remainder = numerator - quotient * denominator;
        // Compare without doubling a remainder that may exceed half of u128.
        let half = remainder.cmp(&(denominator - remainder));
        quotient
            + u128::from(rounding.increments(negative, quotient & 1 == 1, half, remainder != 0))
    };
    let magnitude = i128::try_from(magnitude).ok()?;
    Some(if negative { -magnitude } else { magnitude })
}

/// `unscaled × 10^-scale` against `value`, exactly; see [`Decimal::cmp_f64`].
pub(crate) fn cmp_scaled_f64(unscaled: &Integer, scale: u32, value: f64) -> Option<Ordering> {
    cmp_scaled_f64_admitted_using(
        unscaled,
        scale,
        value,
        &crate::bigint::scratch::Unbounded,
        &mut |_| Ok(()),
    )
    .expect("unbounded integer storage")
}

pub(crate) fn cmp_scaled_f64_admitted_using(
    unscaled: &Integer,
    scale: u32,
    value: f64,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<Ordering>, crate::bigint::LimbScratchError> {
    if value.is_nan() {
        return Ok(None);
    }
    if value.is_infinite() {
        return Ok(Some(if value > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        }));
    }
    let (negative, significand, exponent) = decompose_f64(value).expect("finite was checked");
    let other = if significand == 0 {
        0
    } else if negative {
        -1
    } else {
        1
    };
    let sign = unscaled.signum();
    if sign != other {
        return Ok(Some(sign.cmp(&other)));
    }
    if sign == 0 {
        return Ok(Some(Ordering::Equal));
    }
    let magnitude = cmp_magnitude_binary_admitted_using(
        unscaled,
        scale,
        significand,
        exponent,
        storage,
        admit,
    )?;
    Ok(Some(if sign < 0 {
        magnitude.reverse()
    } else {
        magnitude
    }))
}

fn shape_parts(coefficient: &Integer, scale: u32) -> cost::Shape {
    let mut shape = coefficient.shape();
    shape.scale = u64::from(scale);
    shape
}

fn exact_exponent_admitted(
    coefficient: &Integer,
    scale: u32,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<i64, crate::bigint::LimbScratchError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let digits = if let Some(value) = coefficient.as_i128() {
        u64::from(value.unsigned_abs().ilog10()) + 1
    } else {
        let layout = coefficient.render_layout(0)?;
        admit(cost::NumericOperationLayout::bytes(
            layout.temporary_bytes(),
            0,
        )?)?;
        let groups = coefficient.prepare_decimal_digits_using(storage)?;
        u64::try_from(groups.digits_len()).map_err(|_| SizeOverflow)?
    };
    Ok(i64::try_from(digits).map_err(|_| SizeOverflow)? - i64::from(scale))
}

fn aligned_parts_layout(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
) -> Result<cost::NumericOperationLayout, crate::bigint::LimbScratchError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let scale = ls.max(rs);
    let a = cost::scale_up_layout(left, scale - ls)?;
    let b = cost::scale_up_layout(right, scale - rs)?;
    let peak = a.required_bytes().max(
        a.retained_bytes()
            .checked_add(b.required_bytes())
            .ok_or(SizeOverflow)?,
    );
    let retained = a
        .retained_bytes()
        .checked_add(b.retained_bytes())
        .ok_or(SizeOverflow)?;
    cost::NumericOperationLayout::bytes(peak, retained)
}

fn aligned_parts_using(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
    storage: &impl crate::bigint::scratch::Allocate,
) -> Result<(Integer, Integer, u32), crate::bigint::LimbScratchError> {
    let scale = ls.max(rs);
    Ok((
        scale_up_using(left, scale - ls, storage)?,
        scale_up_using(right, scale - rs, storage)?,
        scale,
    ))
}

fn cmp_parts_admitted_using(
    left: &Integer,
    ls: u32,
    right: &Integer,
    rs: u32,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Ordering, crate::bigint::LimbScratchError> {
    let (sa, sb) = (left.signum(), right.signum());
    if sa != sb {
        return Ok(sa.cmp(&sb));
    }
    if sa == 0 {
        return Ok(Ordering::Equal);
    }
    if ls == rs {
        return Ok(left.cmp(right));
    }
    let (al, ah) = shape_parts(left, ls).comparison_exponents();
    let (bl, bh) = shape_parts(right, rs).comparison_exponents();
    let magnitude = if al > bh {
        Ordering::Greater
    } else if bl > ah {
        Ordering::Less
    } else {
        let a = exact_exponent_admitted(left, ls, storage, admit)?;
        let b = exact_exponent_admitted(right, rs, storage, admit)?;
        match a.cmp(&b) {
            Ordering::Equal => {
                admit(aligned_parts_layout(left, ls, right, rs)?)?;
                let (a, b, _) = aligned_parts_using(left, ls, right, rs, storage)?;
                // The aligned coefficients keep their original signs, so this
                // comparison already has the correct signed order.
                return Ok(a.cmp(&b));
            }
            unequal => unequal,
        }
    };
    Ok(if sa < 0 {
        magnitude.reverse()
    } else {
        magnitude
    })
}

/// `|unscaled| × 10^-scale` against `significand × 2^exponent` (both nonzero).
fn cmp_magnitude_binary_admitted_using(
    unscaled: &Integer,
    scale: u32,
    significand: u64,
    exponent: i32,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Ordering, crate::bigint::LimbScratchError> {
    let decimal_exponent = exact_exponent_admitted(unscaled, scale, storage, admit)?;
    let binade = i64::from(significand.ilog2()) + i64::from(exponent);
    if super::binary::log2_of_pow10(decimal_exponent) + 2 <= binade {
        return Ok(Ordering::Less);
    }
    if super::binary::log2_of_pow10(decimal_exponent - 1) > binade + 1 {
        return Ok(Ordering::Greater);
    }
    if let Some(small) = unscaled.as_i128()
        && let Some(order) = small_magnitude_cmp(small.unsigned_abs(), scale, significand, exponent)
    {
        return Ok(order);
    }
    let shifted_left = if exponent < 0 {
        admit(cost::binary_shift_layout(
            unscaled.binary_bits(),
            exponent.unsigned_abs(),
            0,
        )?)?;
        Some(Integer::from_bigint(unscaled.with_bigint(|big| {
            big.shl_using(exponent.unsigned_abs(), storage)
        })?))
    } else {
        None
    };
    let left_live = shifted_left
        .as_ref()
        .map_or(Ok(0), |value| cost::live_integer_bytes(&[value]))?;
    let shift = if exponent >= 0 {
        exponent.unsigned_abs()
    } else {
        0
    };
    let bits = u64::from(significand.ilog2()) + 1;
    admit(cost::binary_shift_layout(bits, shift, 0)?.with_live(left_live)?)?;
    let right = Integer::from_bigint(BigInt::from_u64(significand).shl_using(shift, storage)?);
    let live = left_live
        .checked_add(cost::live_integer_bytes(&[&right])?)
        .ok_or(crate::bigint::LimbScratchError::SizeOverflow)?;
    admit(cost::scale_up_layout(&right, scale)?.with_live(live)?)?;
    let scaled_right = scale_up_using(&right, scale, storage)?;
    let left = shifted_left.as_ref().unwrap_or(unscaled);
    Ok(left.with_bigint(|a| scaled_right.with_bigint(|b| a.cmp_abs(b))))
}

/// Compare a decimal coefficient and binary significand in machine words when
/// their aligned products fit; wider products use the admitted integer path.
fn small_magnitude_cmp(
    magnitude: u128,
    scale: u32,
    significand: u64,
    exponent: i32,
) -> Option<Ordering> {
    let trailing = significand.trailing_zeros();
    let (significand, exponent) = (
        u128::from(significand >> trailing),
        exponent + trailing.cast_signed(),
    );
    let pow = *POW10.get(usize::try_from(scale).ok()?)?;
    let shift = exponent.unsigned_abs();
    let shl = |value: u128| -> Option<u128> {
        let shifted = value.checked_shl(shift)?;
        (shifted >> shift == value).then_some(shifted)
    };
    Some(if exponent >= 0 {
        magnitude.cmp(&shl(significand)?.checked_mul(pow)?)
    } else {
        shl(magnitude)?.cmp(&significand.checked_mul(pow)?)
    })
}

enum SmallQuotient {
    Exact(Decimal),
    NonTerminating,
}

/// `10^k` for `k ≤ 38`, every power of ten a `u128` holds.
const POW10: [u128; 39] = {
    let mut table = [1_u128; 39];
    let mut k = 1;
    while k < 39 {
        table[k] = table[k - 1] * 10;
        k += 1;
    }
    table
};

/// Exact division by ten over the full coefficient. Multiplying
/// by the inverse of five modulo `2^128` maps every multiple of ten to an even
/// value `2*k`. Rotation rejects odd values (their high bit exceeds the bound)
/// and halves even ones. The bound ensures `10*k` fits, excluding modular wraps.
const fn divide_by_ten_exact(x: u128) -> Option<u128> {
    const INVERSE_FIVE: u128 = 0xcccc_cccc_cccc_cccc_cccc_cccc_cccc_cccd;
    let quotient = x.wrapping_mul(INVERSE_FIVE).rotate_right(1);
    if quotient <= u128::MAX / 10 {
        Some(quotient)
    } else {
        None
    }
}

/// `magnitude` with up to `limit` trailing decimal zeros removed, and how many
/// were. Halving steps (16, 8, 4, 2, 1 digits) on a `u64` when the magnitude
/// fits one, so the common case is a handful of multiply-shift remainders
/// rather than a library call per digit.
fn strip_zeros(magnitude: u128, limit: u32) -> (u128, u32) {
    let mut removed = 0_u32;
    if let Ok(mut small) = u64::try_from(magnitude) {
        if limit == 0 || !small.is_multiple_of(10) {
            return (magnitude, 0);
        }
        for (step, unit) in [
            (16_u32, 10_000_000_000_000_000_u64),
            (8, 100_000_000),
            (4, 10_000),
            (2, 100),
            (1, 10),
        ] {
            while removed + step <= limit && small != 0 && small.is_multiple_of(unit) {
                small /= unit;
                removed += step;
            }
        }
        return (u128::from(small), removed);
    }
    let mut value = magnitude;
    while removed < limit && value != 0 {
        let Some(quotient) = divide_by_ten_exact(value) else {
            break;
        };
        value = quotient;
        removed += 1;
    }
    (value, removed)
}

pub(crate) fn scale_up_using(
    value: &Integer,
    digits: u32,
    storage: &impl crate::bigint::scratch::Allocate,
) -> Result<Integer, crate::bigint::LimbScratchError> {
    if digits == 0 || value.is_zero() {
        return value.copy_using(storage);
    }
    if digits <= MAX_I128_POW10
        && let Some(small) = value.as_i128()
        && let Some(product) =
            small.checked_mul(i128::try_from(POW10[digits as usize]).expect("10^38 fits i128"))
    {
        return Ok(Integer::from_i128(product));
    }
    value
        .with_bigint(|big| big.mul_pow10_using(digits, storage))
        .map(Integer::from_bigint)
}

/// `⌊n / d⌋` rounded in direction `rounding` for the exact sign `negative`
/// (`n`, `d` non-negative magnitudes, `d` nonzero); the magnitude of the result.
pub(crate) fn round_quotient(
    numerator: &Integer,
    denominator: &Integer,
    rounding: Rounding,
    negative: bool,
) -> Integer {
    round_quotient_using(
        numerator,
        denominator,
        rounding,
        negative,
        &crate::bigint::scratch::Unbounded,
    )
    .expect("unbounded integer storage")
}

fn round_quotient_using(
    numerator: &Integer,
    denominator: &Integer,
    rounding: Rounding,
    negative: bool,
    storage: &impl crate::bigint::scratch::Allocate,
) -> Result<Integer, super::ExactOperationError> {
    round_quotient_admitted_using(
        numerator,
        denominator,
        rounding,
        negative,
        storage,
        &mut |_| Ok(()),
    )
}

fn round_quotient_admitted_using(
    numerator: &Integer,
    denominator: &Integer,
    rounding: Rounding,
    negative: bool,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Integer, super::ExactOperationError> {
    admit(cost::integer_division_layout(
        numerator.limb_len(),
        denominator.limb_len(),
    )?)?;
    let (quotient, remainder) = numerator.div_rem_using(denominator, storage)?;
    if remainder.is_zero() {
        return Ok(quotient);
    }
    let live = cost::live_integer_bytes(&[&quotient, &remainder])?;
    admit(
        remainder
            .operation_layout(&remainder, cost::IntegerOperation::Add)?
            .with_live(live)?,
    )?;
    let twice = remainder.add_using(&remainder, storage)?;
    let half = twice.cmp(denominator);
    drop(twice);
    drop(remainder);
    if rounding.increments(negative, quotient.is_odd(), half, true) {
        let live = cost::live_integer_bytes(&[&quotient])?;
        admit(
            quotient
                .operation_layout(&Integer::ONE, cost::IntegerOperation::Add)?
                .with_live(live)?,
        )?;
        Ok(quotient.add_using(&Integer::ONE, storage)?)
    } else {
        Ok(quotient)
    }
}

/// Split `coefficient`'s magnitude at `drop` digits: the kept (truncated) signed
/// coefficient, and whether `rounding` increments its magnitude.
fn discard_digits_admitted_using(
    coefficient: &Integer,
    drop: u64,
    rounding: Rounding,
    negative: bool,
    storage: &impl crate::bigint::scratch::Allocate,
    admit: &mut impl FnMut(cost::NumericOperationLayout) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<(Integer, bool), crate::bigint::LimbScratchError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    if coefficient.is_zero() {
        return Ok((Integer::ZERO, false));
    }
    // A certified upper bound is enough for this strict early decision.
    // Close cases still execute the exact native quotient and comparison.
    if drop > cost::digits_for_bits(coefficient.binary_bits()) {
        return Ok((
            Integer::ZERO,
            rounding.increments(negative, false, Ordering::Less, true),
        ));
    }
    if let Some(value) = coefficient.as_i128()
        && drop <= u64::from(MAX_I128_POW10)
    {
        let unit = POW10[usize::try_from(drop).expect("at most 38")];
        let magnitude = value.unsigned_abs();
        let (kept, rest) = (magnitude / unit, magnitude % unit);
        let half = (rest * 2).cmp(&unit);
        let increment = rounding.increments(negative, kept & 1 == 1, half, rest != 0);
        let kept = Integer::from(kept);
        return Ok((
            if negative { kept.negated_owned() } else { kept },
            increment,
        ));
    }
    admit(cost::power_of_ten_layout(drop)?)?;
    let power = BigInt::pow10_wide_using(drop, storage)?;
    let power_live = power.allocated_bytes();
    admit(
        cost::integer_division_layout(coefficient.limb_len(), power.limb_len() as u64)?
            .with_live(power_live)?,
    )?;
    let (kept, rest) = coefficient
        .with_bigint(|big| big.div_rem_using(&power, storage))?
        .expect("power of ten is nonzero");
    let kept = Integer::from_bigint(kept);
    let rest = Integer::from_bigint(rest.with_sign(false));
    if rest.is_zero() {
        return Ok((kept, false));
    }
    let live = cost::live_integer_bytes(&[&kept, &rest])?
        .checked_add(power_live)
        .ok_or(SizeOverflow)?;
    admit(
        rest.operation_layout(&rest, cost::IntegerOperation::Add)?
            .with_live(live)?,
    )?;
    let twice = rest.add_using(&rest, storage)?;
    let half = twice.with_bigint(|big| big.cmp(&power));
    let increment = rounding.increments(negative, kept.is_odd(), half, true);
    Ok((kept, increment))
}

/// `value` with every factor `prime` (2 or 5) divided out, and how many there
/// were, in chunks of the largest power that fits one machine division.
pub(crate) fn strip_factor(value: BigInt, prime: u64) -> (BigInt, u32) {
    strip_factor_using(value, prime, &crate::bigint::scratch::Unbounded)
        .expect("unbounded integer storage")
}

fn strip_factor_using(
    mut value: BigInt,
    prime: u64,
    storage: &impl crate::bigint::scratch::Allocate,
) -> Result<(BigInt, u32), super::ExactOperationError> {
    let (chunk, chunk_power) = if prime == 2 {
        (1_u64 << 32, 32)
    } else {
        (5_u64.pow(27), 27)
    };
    let mut count = 0_u32;
    loop {
        match value.div_rem_using(&BigInt::from_u64(chunk), storage)? {
            Some((quotient, remainder)) if remainder.is_zero() && !value.is_zero() => {
                value = quotient;
                count = count
                    .checked_add(chunk_power)
                    .ok_or(ExactError::ScaleOverflow)?;
            }
            _ => break,
        }
    }
    loop {
        match value.div_rem_using(&BigInt::from_u64(prime), storage)? {
            Some((quotient, remainder)) if remainder.is_zero() && !value.is_zero() => {
                value = quotient;
                count = count.checked_add(1).ok_or(ExactError::ScaleOverflow)?;
            }
            _ => break,
        }
    }
    Ok((value, count))
}

impl Default for Decimal {
    fn default() -> Self {
        Self::ZERO
    }
}

impl From<i128> for Decimal {
    fn from(value: i128) -> Self {
        Self::from_integer(Integer::from_i128(value))
    }
}

impl Decimal {
    fn parse_with_storage(
        lexical: &str,
        storage: &impl crate::bigint::scratch::Allocate,
    ) -> Result<Self, super::ExactParseError> {
        let Some((negative, whole, fraction)) = crate::numeric::decimal_lexical_parts(lexical)
        else {
            return Err(super::ExactParseError::InvalidLexical {
                kind: ExactKind::Decimal,
                reason: "expected an optional sign then digits with at most one '.'",
            });
        };
        // Check the original lexical scale before reducing it. Fractional
        // trailing zeros are removed on borrowed slices, before coefficient
        // conversion; no concatenated text or later big normalization is needed.
        u32::try_from(fraction.len()).map_err(|_| super::ExactParseError::ScaleOverflow)?;
        let fraction_end = fraction
            .as_bytes()
            .iter()
            .rposition(|&byte| byte != b'0')
            .map_or(0, |index| index + 1);
        let fraction = &fraction[..fraction_end];
        let scale =
            u32::try_from(fraction.len()).map_err(|_| super::ExactParseError::ScaleOverflow)?;
        let whole_start = whole
            .as_bytes()
            .iter()
            .position(|&byte| byte != b'0')
            .unwrap_or(whole.len());
        let whole = &whole[whole_start..];
        let digits = whole
            .len()
            .checked_add(fraction.len())
            .ok_or(super::ExactParseError::ScaleOverflow)?;
        let unscaled = if digits <= crate::bigint::DECIMAL_CHUNK {
            // Nineteen decimal digits fit u64; widen before restoring the sign.
            let magnitude = whole
                .bytes()
                .fold(0_u64, |acc, digit| acc * 10 + u64::from(digit - b'0'));
            let magnitude = fraction
                .bytes()
                .fold(magnitude, |acc, digit| acc * 10 + u64::from(digit - b'0'));
            let magnitude = i128::from(magnitude);
            Integer::from_i128(if negative { -magnitude } else { magnitude })
        } else if digits <= usize::try_from(MAX_I128_POW10).expect("a small constant") {
            let magnitude = whole
                .bytes()
                .chain(fraction.bytes())
                .fold(0_i128, |acc, digit| acc * 10 + i128::from(digit - b'0'));
            Integer::from_i128(if negative { -magnitude } else { magnitude })
        } else {
            parse_wide_coefficient(whole, fraction, negative, storage)?
        };
        if unscaled.is_zero() {
            return Ok(Self::ZERO);
        }
        // A nonzero coefficient at nonzero scale ends in the last digit of
        // the trimmed fraction, which is nonzero. These parts are canonical.
        Ok(Self { unscaled, scale })
    }
}

// Keep the existing wide conversion tree and its storage frame off short inputs.
#[cold]
fn parse_wide_coefficient(
    whole: &str,
    fraction: &str,
    negative: bool,
    storage: &impl crate::bigint::scratch::Allocate,
) -> Result<Integer, super::ExactParseError> {
    let magnitude =
        BigInt::from_decimal_bytes_using(whole.bytes().chain(fraction.bytes()), negative, storage)
            .map_err(super::ExactParseError::Storage)?
            .expect("validated as a decimal lexical");
    Ok(Integer::from_bigint(magnitude))
}

super::error::lexical_entry! {
    Decimal;
    try_from_lexical {
    /// Read an exact decimal with fallible native limb destinations.
    ///
    /// # Errors
    /// Distinguishes borrowed lexical/scale refusal from physical allocation.
    }
    from_str {
    #[allow(clippy::inline_always, reason = "measured parse/render callers must retain the coefficient representation across this adapter")]
    #[inline(always)]
    /// Parse the `xsd:decimal` lexical space (XSD 1.1 Part 2 §3.3.3.1) of any
    /// length: an optional sign, then digits with at most one `.` and at least one
    /// digit (`.5`, `1.`, `-0012.3400`). No whitespace is trimmed, matching
    /// [`crate::numeric::parse_decimal`]. Scanning is linear in the length;
    /// spilled coefficients additionally require quadratic base conversion.
    ///
    /// # Errors
    ///
    /// [`ExactError::InvalidLexical`] for text outside the lexical space;
    /// [`ExactError::ScaleOverflow`] for more than `u32::MAX` fractional digits.
    }
}

impl fmt::Display for Decimal {
    /// The canonical lexical form.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.prepare_text().map_err(|_| fmt::Error)?.write_fmt(f)
    }
}

#[cfg(test)]
mod physical_render_tests {
    use super::{DecimalTextError, append_scaled_integer_with_memory};
    use purrdf_lex::allocation::{Admission, Memory, StorageError};

    #[derive(Debug)]
    struct Account {
        live: usize,
        peak: usize,
        ceiling: usize,
        refused: Option<usize>,
    }

    impl Admission for Account {
        fn resize(&mut self, live: usize) -> Result<(), StorageError> {
            if live > self.ceiling {
                self.refused = Some(live);
                return Err(StorageError::AdmissionFailed);
            }
            self.live = live;
            self.peak = self.peak.max(live);
            Ok(())
        }
    }

    #[test]
    fn decimal_groups_share_spelling_and_release_only_destroyed_scratch() {
        let mut account = Account {
            live: 0,
            peak: 0,
            ceiling: usize::MAX,
            refused: None,
        };
        let mut memory = Memory::new(&mut account);
        let mut output = memory.string("prefix:").unwrap();
        for (value, scale, expected) in [
            ("0", 19, "0"),
            ("-1", 3, "-0.001"),
            ("1000", 2, "10"),
            ("-1200100", 4, "-120.01"),
            (
                "123456789012345678901234567890123456789000",
                7,
                "12345678901234567890123456789012345.6789",
            ),
        ] {
            output.truncate("prefix:".len());
            let coefficient = value.parse::<crate::exact::Integer>().unwrap().to_bigint();
            append_scaled_integer_with_memory(&coefficient, scale, &mut output, &mut memory)
                .unwrap();
            assert_eq!(output.strip_prefix("prefix:"), Some(expected));
            assert_eq!(memory.admitted_bytes(), output.capacity());
        }
        memory.release_string(output).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
        assert_eq!(account.live, 0);
        assert!(account.peak > 0);
    }

    #[test]
    fn decimal_group_and_output_refusals_keep_the_original_prefix_and_account() {
        let large = "7".repeat(160_000);
        for lexical in [
            "1234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890",
            large.as_str(),
        ] {
            let coefficient = lexical
                .parse::<crate::exact::Integer>()
                .unwrap()
                .to_bigint();
            let layout = coefficient.decimal_render_layout(7).unwrap();
            assert!(layout.temporary_bytes() > 0);
            for allowed_temporary in [0, layout.temporary_bytes()] {
                let mut account = Account {
                    live: 0,
                    peak: 0,
                    ceiling: usize::MAX,
                    refused: None,
                };
                let mut output = Memory::new(&mut account).string("prefix:").unwrap();
                let baseline = output.capacity();
                account.ceiling = baseline + allowed_temporary;
                let mut memory = Memory::resume(&mut account, baseline);
                assert_eq!(
                    append_scaled_integer_with_memory(&coefficient, 7, &mut output, &mut memory),
                    Err(DecimalTextError::Storage(StorageError::AdmissionFailed))
                );
                assert_eq!(output, "prefix:");
                assert_eq!(memory.admitted_bytes(), baseline);
                memory.release_string(output).unwrap();
                assert_eq!(account.live, 0);
                assert!(account.refused.is_some());
            }
        }
    }
}

impl fmt::Debug for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Decimal({self})")
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_using(other, &crate::bigint::scratch::Unbounded)
            .expect("unbounded integer storage")
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Add<&Decimal> for &Decimal {
    type Output = Decimal;
    fn add(self, rhs: &Decimal) -> Decimal {
        self.add_using(rhs, &crate::bigint::scratch::Unbounded)
            .expect("unbounded integer storage")
    }
}

impl Sub<&Decimal> for &Decimal {
    type Output = Decimal;
    fn sub(self, rhs: &Decimal) -> Decimal {
        self.sub_using(rhs, &crate::bigint::scratch::Unbounded)
            .expect("unbounded integer storage")
    }
}

impl Neg for &Decimal {
    type Output = Decimal;
    fn neg(self) -> Decimal {
        self.neg_using(&crate::bigint::scratch::Unbounded)
            .expect("unbounded integer storage")
    }
}

impl Neg for Decimal {
    type Output = Self;
    fn neg(self) -> Self {
        -&self
    }
}

forward_by_value!(Decimal: Add add, Sub sub);
