//! Numeric keys for ordering. Equality predicates and statistics keep their own policies.

use std::{cmp::Ordering, collections::HashMap, sync::Arc};

use crate::table::DataTable;

const FIRST_ROUNDED_INTEGER: f64 = (1u64 << 53) as f64;
const I128_UPPER_BOUND: f64 = -(i128::MIN as f64);

#[derive(Clone, Copy, Debug)]
pub(crate) enum OrderedNumber {
    Float(f64),
    Integer(i128),
}

impl OrderedNumber {
    pub(crate) fn from_parsed(raw: &str, value: f64) -> Self {
        if value.abs() >= FIRST_ROUNDED_INTEGER
            && let Some(integer) = exact_integer(raw.trim())
            && compare_integer_to_float(integer, value) != Ordering::Equal
        {
            Self::Integer(integer)
        } else {
            Self::Float(value)
        }
    }

    pub(crate) fn cmp(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::Integer(a), Self::Integer(b)) => a.cmp(&b),
            (Self::Integer(a), Self::Float(b)) => compare_integer_to_float(a, b),
            (Self::Float(a), Self::Integer(b)) => compare_integer_to_float(b, a).reverse(),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(&b).expect("finite numeric keys"),
        }
    }
}

fn compare_integer_to_float(integer: i128, float: f64) -> Ordering {
    if float >= I128_UPPER_BOUND {
        return Ordering::Less;
    }
    if float < -I128_UPPER_BOUND {
        return Ordering::Greater;
    }
    integer.cmp(&(float as i128)).then_with(|| {
        0.0_f64
            .partial_cmp(&float.fract())
            .expect("finite numeric key")
    })
}

fn exact_integer(raw: &str) -> Option<i128> {
    let negative = raw.starts_with('-');
    let unsigned = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let scale = exponent.checked_sub(fraction.len() as i64)?;
    let digits = whole.len() + fraction.len();
    let retained = digits.checked_sub(usize::try_from(scale.saturating_neg().max(0)).ok()?)?;
    if scale > 38 || digits == 0 {
        return None;
    }
    let mut integer = 0i128;
    for (i, byte) in whole.bytes().chain(fraction.bytes()).enumerate() {
        let digit = i128::from(byte.checked_sub(b'0').filter(|&digit| digit <= 9)?);
        if i < retained {
            integer =
                integer
                    .checked_mul(10)?
                    .checked_add(if negative { -digit } else { digit })?;
        } else if digit != 0 {
            return None;
        }
    }
    for _ in 0..scale.max(0) {
        integer = integer.checked_mul(10)?;
    }
    Some(integer)
}

/// Reuses the ordinary float cache. Only rows that actually lose integer precision
/// need an additional key for ordering.
#[derive(Clone, Debug, Default)]
pub(crate) struct OrderedColumn {
    floats: Arc<Vec<f64>>,
    corrections: Arc<HashMap<usize, i128>>,
}

impl OrderedColumn {
    pub(crate) fn prepare(table: &DataTable, col: usize, parallel: bool) -> Self {
        let floats = table.prepare_numeric_col(col, parallel);
        let corrections = floats
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, value)| value.abs() >= FIRST_ROUNDED_INTEGER)
            .filter_map(|(row, value)| {
                match OrderedNumber::from_parsed(&table.cell(row, col), value) {
                    OrderedNumber::Integer(integer) => Some((row, integer)),
                    OrderedNumber::Float(_) => None,
                }
            })
            .collect();
        Self {
            floats,
            corrections: Arc::new(corrections),
        }
    }

    pub(crate) fn get(&self, row: usize) -> Option<OrderedNumber> {
        let value = *self.floats.get(row)?;
        value.is_finite().then(|| {
            self.corrections
                .get(&row)
                .copied()
                .map_or(OrderedNumber::Float(value), OrderedNumber::Integer)
        })
    }

    pub(crate) fn uncorrected(&self) -> Option<&[f64]> {
        self.corrections.is_empty().then_some(&self.floats)
    }

    pub(crate) fn sort_cmp(&self, a: usize, b: usize, reverse: bool) -> Ordering {
        if let Some(floats) = self.uncorrected() {
            return float_sort_cmp(floats[a], floats[b], reverse);
        }
        match (self.get(a), self.get(b)) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => {
                if reverse {
                    b.cmp(a)
                } else {
                    a.cmp(b)
                }
            }
        }
    }
}

pub(crate) fn float_sort_cmp(a: f64, b: f64, reverse: bool) -> Ordering {
    match (a.is_finite(), b.is_finite()) {
        (false, false) => Ordering::Equal,
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        (true, true) => {
            let order = if a < b {
                Ordering::Less
            } else if a > b {
                Ordering::Greater
            } else {
                Ordering::Equal
            };
            if reverse { order.reverse() } else { order }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_number_keys_keep_an_exact_total_order() {
        let low = OrderedNumber::Float(9_007_199_254_740_992.0);
        for s in [
            "9007199254740993",
            "9007199254740993.0",
            "9.007199254740993e15",
        ] {
            let high = OrderedNumber::from_parsed(s, s.parse().unwrap());
            assert_eq!(low.cmp(high), Ordering::Less, "{s}");
            assert_eq!(high.cmp(low), Ordering::Greater, "{s}");
        }
        assert_eq!(exact_integer(&i128::MIN.to_string()), Some(i128::MIN));
        assert_eq!(exact_integer(&i128::MAX.to_string()), Some(i128::MAX));
        assert_eq!(exact_integer("12.3"), None);
        assert_eq!(exact_integer("12.300e1"), Some(123));
        assert_eq!(
            compare_integer_to_float(i128::MAX, I128_UPPER_BOUND),
            Ordering::Less
        );
        assert_eq!(compare_integer_to_float(-1, -1.5), Ordering::Greater);
    }
}
