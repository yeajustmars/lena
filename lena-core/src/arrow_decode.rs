// lena-core/src/arrow_decode.rs

//! Zero-JSON Apache Arrow `RecordBatch` decoding helpers shared by embedded and remote backends.

use arrow::{
    array::{
        Array, BooleanArray, Int64Array, LargeStringArray, StringArray, StringViewArray,
        UInt64Array,
    },
    record_batch::RecordBatch,
};

/// Extracts a UTF-8 string value at `(col_idx, row_idx)` across `Utf8`, `Utf8View`, and `LargeUtf8`.
#[must_use]
pub fn col_str(batch: &RecordBatch, col_idx: usize, row_idx: usize) -> Option<&str> {
    let col = batch.columns().get(col_idx)?;
    if col.is_null(row_idx) {
        return None;
    }
    if let Some(arr) = col.as_any().downcast_ref::<StringArray>() {
        Some(arr.value(row_idx))
    } else if let Some(arr) = col.as_any().downcast_ref::<StringViewArray>() {
        Some(arr.value(row_idx))
    } else if let Some(arr) = col.as_any().downcast_ref::<LargeStringArray>() {
        Some(arr.value(row_idx))
    } else {
        None
    }
}

/// Extracts an owned `String` at `(col_idx, row_idx)`, defaulting to empty string on null/missing.
#[must_use]
pub fn col_string_or_empty(batch: &RecordBatch, col_idx: usize, row_idx: usize) -> String {
    col_str(batch, col_idx, row_idx)
        .unwrap_or_default()
        .to_string()
}

/// Extracts an `i64` at `(col_idx, row_idx)`, supporting `Int64Array` and `UInt64Array`.
#[must_use]
pub fn col_i64(batch: &RecordBatch, col_idx: usize, row_idx: usize) -> Option<i64> {
    let col = batch.columns().get(col_idx)?;
    if col.is_null(row_idx) {
        return None;
    }
    if let Some(arr) = col.as_any().downcast_ref::<Int64Array>() {
        Some(arr.value(row_idx))
    } else if let Some(arr) = col.as_any().downcast_ref::<UInt64Array>() {
        i64::try_from(arr.value(row_idx)).ok()
    } else {
        None
    }
}

/// Extracts a `u64` at `(col_idx, row_idx)`, supporting `UInt64Array` and non-negative `Int64Array`.
#[must_use]
pub fn col_u64(batch: &RecordBatch, col_idx: usize, row_idx: usize) -> Option<u64> {
    let col = batch.columns().get(col_idx)?;
    if col.is_null(row_idx) {
        return None;
    }
    if let Some(arr) = col.as_any().downcast_ref::<UInt64Array>() {
        Some(arr.value(row_idx))
    } else if let Some(arr) = col.as_any().downcast_ref::<Int64Array>() {
        u64::try_from(arr.value(row_idx)).ok()
    } else {
        None
    }
}

/// Extracts a `bool` at `(col_idx, row_idx)`.
#[must_use]
pub fn col_bool(batch: &RecordBatch, col_idx: usize, row_idx: usize) -> Option<bool> {
    let col = batch.columns().get(col_idx)?;
    if col.is_null(row_idx) {
        return None;
    }
    col.as_any()
        .downcast_ref::<BooleanArray>()
        .map(|arr| arr.value(row_idx))
}

/// Collects column 0 as non-empty strings across all batches. Safely returns empty `Vec` on 0 batches.
#[must_use]
pub fn collect_single_string_col(batches: &[RecordBatch]) -> Vec<String> {
    let total: usize = batches.iter().map(RecordBatch::num_rows).sum();
    let mut out = Vec::with_capacity(total);
    for batch in batches {
        for row in 0..batch.num_rows() {
            if let Some(s) = col_str(batch, 0, row)
                && !s.is_empty()
            {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// Collects columns `(0, 1)` as string pairs across all batches. Safely returns empty `Vec` on 0 batches.
#[must_use]
pub fn collect_string_pair_cols(batches: &[RecordBatch]) -> Vec<(String, String)> {
    let total: usize = batches.iter().map(RecordBatch::num_rows).sum();
    let mut out = Vec::with_capacity(total);
    for batch in batches {
        for row in 0..batch.num_rows() {
            if let (Some(a), Some(b)) = (col_str(batch, 0, row), col_str(batch, 1, row))
                && !a.is_empty()
                && !b.is_empty()
            {
                out.push((a.to_string(), b.to_string()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::datatypes::{DataType, Field, Schema};
    use std::sync::Arc;

    #[test]
    fn test_empty_and_zero_row_batches() {
        assert!(collect_single_string_col(&[]).is_empty());
        assert!(collect_string_pair_cols(&[]).is_empty());

        let schema = Arc::new(Schema::new(vec![
            Field::new("a", DataType::Utf8, true),
            Field::new("b", DataType::Utf8, true),
        ]));
        let empty_batch = RecordBatch::new_empty(schema);
        assert!(collect_single_string_col(std::slice::from_ref(&empty_batch)).is_empty());
        assert!(collect_string_pair_cols(std::slice::from_ref(&empty_batch)).is_empty());
    }

    #[test]
    fn test_string_extractors_across_utf8_variants_and_nulls() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("utf8", DataType::Utf8, true),
            Field::new("view", DataType::Utf8View, true),
            Field::new("large", DataType::LargeUtf8, true),
            Field::new("num", DataType::Int64, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec![Some("alpha"), None])),
                Arc::new(StringViewArray::from(vec![Some("beta_view"), None])),
                Arc::new(LargeStringArray::from(vec![Some("gamma_large"), None])),
                Arc::new(Int64Array::from(vec![Some(1), Some(2)])),
            ],
        )
        .unwrap();

        assert_eq!(col_str(&batch, 0, 0), Some("alpha"));
        assert_eq!(col_str(&batch, 1, 0), Some("beta_view"));
        assert_eq!(col_str(&batch, 2, 0), Some("gamma_large"));

        assert_eq!(col_str(&batch, 0, 1), None);
        assert_eq!(col_str(&batch, 1, 1), None);
        assert_eq!(col_str(&batch, 2, 1), None);

        assert_eq!(col_string_or_empty(&batch, 0, 0), "alpha");
        assert_eq!(col_string_or_empty(&batch, 0, 1), "");
        assert_eq!(col_string_or_empty(&batch, 99, 0), "");
        assert_eq!(col_str(&batch, 3, 0), None);
    }

    #[test]
    fn test_numeric_and_bool_extractors() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("i64_col", DataType::Int64, true),
            Field::new("u64_col", DataType::UInt64, true),
            Field::new("bool_col", DataType::Boolean, true),
            Field::new("str_col", DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![Some(42), Some(-7), None])),
                Arc::new(UInt64Array::from(vec![Some(99), Some(u64::MAX), None])),
                Arc::new(BooleanArray::from(vec![Some(true), Some(false), None])),
                Arc::new(StringArray::from(vec![Some("x"), Some("y"), None])),
            ],
        )
        .unwrap();

        assert_eq!(col_i64(&batch, 0, 0), Some(42));
        assert_eq!(col_i64(&batch, 0, 1), Some(-7));
        assert_eq!(col_i64(&batch, 0, 2), None);
        assert_eq!(col_i64(&batch, 1, 0), Some(99));
        assert_eq!(col_i64(&batch, 1, 1), None);
        assert_eq!(col_i64(&batch, 3, 0), None);

        assert_eq!(col_u64(&batch, 1, 0), Some(99));
        assert_eq!(col_u64(&batch, 1, 1), Some(u64::MAX));
        assert_eq!(col_u64(&batch, 1, 2), None);
        assert_eq!(col_u64(&batch, 0, 0), Some(42));
        assert_eq!(col_u64(&batch, 0, 1), None);
        assert_eq!(col_u64(&batch, 3, 0), None);

        assert_eq!(col_bool(&batch, 2, 0), Some(true));
        assert_eq!(col_bool(&batch, 2, 1), Some(false));
        assert_eq!(col_bool(&batch, 2, 2), None);
        assert_eq!(col_bool(&batch, 0, 0), None);
        assert_eq!(col_bool(&batch, 99, 0), None);
    }

    #[test]
    fn test_collect_helpers_skip_nulls_and_empty_strings() {
        let schema1 = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8View, true)]));
        let b1 = RecordBatch::try_new(
            Arc::clone(&schema1),
            vec![Arc::new(StringViewArray::from(vec![
                Some("first"),
                None,
                Some(""),
            ]))],
        )
        .unwrap();
        let b2 = RecordBatch::try_new(
            schema1,
            vec![Arc::new(StringViewArray::from(vec![Some("second")]))],
        )
        .unwrap();
        assert_eq!(
            collect_single_string_col(&[b1, b2]),
            vec!["first", "second"]
        );

        let schema2 = Arc::new(Schema::new(vec![
            Field::new("src", DataType::Utf8, true),
            Field::new("dst", DataType::LargeUtf8, true),
        ]));
        let p1 = RecordBatch::try_new(
            schema2,
            vec![
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("b"),
                    None,
                    Some(""),
                ])),
                Arc::new(LargeStringArray::from(vec![
                    Some("x"),
                    None,
                    Some("y"),
                    Some("z"),
                ])),
            ],
        )
        .unwrap();
        assert_eq!(
            collect_string_pair_cols(&[p1]),
            vec![("a".to_string(), "x".to_string())]
        );
    }
}
