//! ND-EDN Emitter for Lena Adapters.
//! Ensures adapters emit compliant EDN without depending on the full `mesodb-core` runtime.

use std::fmt::{self, Write};
use std::io;

use crate::writer::WorkerEdnBuffer;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EdnValue<'a> {
    String(&'a str),
    Int(i64),
    Float(f64),
    Bool(bool),
    Ref(u64),
    Keyword(&'a str),
    Inst(&'a str), // Valid-time timestamp: YYYY-MM-DDTHH:MM:SS.sssZ
}

impl fmt::Display for EdnValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(s) => {
                f.write_char('"')?;
                for c in s.chars() {
                    match c {
                        '"' => f.write_str("\\\"")?,
                        '\\' => f.write_str("\\\\")?,
                        '\n' => f.write_str("\\n")?,
                        '\r' => f.write_str("\\r")?,
                        '\t' => f.write_str("\\t")?,
                        _ => f.write_char(c)?,
                    }
                }
                f.write_char('"')
            }
            Self::Keyword(k) => {
                // Ensure keywords have exactly one leading colon and are valid strings.
                if k.starts_with(':') {
                    f.write_str(k)
                } else {
                    f.write_char(':')?;
                    f.write_str(k)
                }
            }
            Self::Int(i) => write!(f, "{i}"),
            Self::Float(fl) => write!(f, "{fl}"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Ref(r) => write!(f, "{r}"),
            Self::Inst(ts) => {
                f.write_str("#inst \"")?;
                f.write_str(ts)?;
                f.write_char('"')
            }
        }
    }
}

/// Accumulates facts for a single logical transaction and formats them as a valid EDN vector.
#[derive(Debug)]
pub struct TransactionBuilder {
    buffer: String,
    fact_count: usize,
}

impl Default for TransactionBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TransactionBuilder {
    /// Creates a new transaction builder with a default 1 KiB buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(1024)
    }

    /// Creates a new transaction builder pre-allocated to `capacity` bytes.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let mut buffer = String::with_capacity(capacity.max(2));
        buffer.push('[');
        Self {
            buffer,
            fact_count: 0,
        }
    }

    /// Resets the builder to an empty transaction while retaining its allocated heap capacity.
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.buffer.push('[');
        self.fact_count = 0;
    }

    /// Returns `true` if no facts have been added since construction or the last [`Self::clear`].
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.fact_count == 0
    }

    /// Returns the number of facts accumulated in the current transaction.
    #[must_use]
    pub const fn fact_count(&self) -> usize {
        self.fact_count
    }

    /// Adds an assertion fact (`:db/add`) to the transaction.
    ///
    /// # Errors
    /// Returns `fmt::Error` if string formatting fails.
    pub fn add(
        &mut self,
        entity: u64,
        attribute: &str,
        value: EdnValue,
    ) -> Result<&mut Self, fmt::Error> {
        self.push_fact(":db/add", entity, attribute, value, None)?;
        Ok(self)
    }

    /// Adds an assertion fact (`:db/add`) to the transaction with valid time.
    ///
    /// # Errors
    /// Returns `fmt::Error` if string formatting fails.
    pub fn add_with_time(
        &mut self,
        entity: u64,
        attribute: &str,
        value: EdnValue,
        valid_time: EdnValue,
    ) -> Result<&mut Self, fmt::Error> {
        self.push_fact(":db/add", entity, attribute, value, Some(valid_time))?;
        Ok(self)
    }

    /// Adds a retraction fact (`:db/retract`) to the transaction.
    ///
    /// # Errors
    /// Returns `fmt::Error` if string formatting fails.
    pub fn retract(
        &mut self,
        entity: u64,
        attribute: &str,
        value: EdnValue,
    ) -> Result<&mut Self, fmt::Error> {
        self.push_fact(":db/retract", entity, attribute, value, None)?;
        Ok(self)
    }

    fn push_fact(
        &mut self,
        op: &str,
        entity: u64,
        attribute: &str,
        value: EdnValue,
        valid_time: Option<EdnValue>,
    ) -> Result<(), fmt::Error> {
        if self.fact_count > 0 {
            self.buffer.push(' ');
        }
        if let Some(vt) = valid_time {
            // Note: MesoDB expects the 4th cell to be the transaction ID (or a placeholder like _ or -1)
            // when specifying a 5th cell (valid-time). We use _ as a placeholder.
            write!(self.buffer, "[{op} {entity} {attribute} {value} _ {vt}]")?;
        } else {
            write!(self.buffer, "[{op} {entity} {attribute} {value}]")?;
        }
        self.fact_count += 1;
        Ok(())
    }

    /// Finalizes the current transaction directly into a [`WorkerEdnBuffer`] and resets the
    /// builder in place without allocating an intermediate `String`.
    ///
    /// If the builder is empty (`is_empty() == true`), nothing is written and `Ok(())` is returned.
    ///
    /// # Errors
    /// Returns any I/O error reported by [`WorkerEdnBuffer::push_line`].
    pub fn finish_into(&mut self, out: &mut WorkerEdnBuffer) -> io::Result<()> {
        if self.fact_count == 0 {
            return Ok(());
        }
        self.buffer.push(']');
        let res = out.push_line(&self.buffer);
        self.clear();
        res
    }

    /// Returns the finalized ND-EDN transaction string.
    #[must_use]
    pub fn finish(mut self) -> String {
        self.buffer.push(']');
        self.buffer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::EdnWriter;
    use std::sync::{Arc, Mutex, PoisonError};

    #[derive(Clone, Default)]
    struct CaptureSink(Arc<Mutex<Vec<u8>>>);

    impl io::Write for CaptureSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_edn_value_formatting() {
        assert_eq!(EdnValue::Int(42).to_string(), "42");
        assert_eq!(EdnValue::Bool(true).to_string(), "true");
        assert_eq!(
            EdnValue::Keyword(":type/function").to_string(),
            ":type/function"
        );
        assert_eq!(
            EdnValue::Keyword("type/function").to_string(),
            ":type/function"
        );
        assert_eq!(EdnValue::Ref(999).to_string(), "999");

        let s = EdnValue::String("Line 1\nLine 2 with \"quotes\"");
        assert_eq!(s.to_string(), r#""Line 1\nLine 2 with \"quotes\"""#);
    }

    #[test]
    fn test_transaction_builder() {
        let mut tx = TransactionBuilder::new();
        tx.add(1001, ":entity/type", EdnValue::Keyword(":type/function"))
            .unwrap();
        tx.add(1001, ":symbol/name", EdnValue::String("process_order"))
            .unwrap();

        let result = tx.finish();
        assert_eq!(
            result,
            r#"[[:db/add 1001 :entity/type :type/function] [:db/add 1001 :symbol/name "process_order"]]"#
        );
    }

    #[test]
    fn test_transaction_builder_reuse_and_clear_parity() {
        let sink = CaptureSink::default();
        let writer = EdnWriter::with_sink(sink.clone(), 4096, 4096, 8);

        let mut reusable = TransactionBuilder::with_capacity(2048);
        assert!(reusable.is_empty());
        let initial_cap = reusable.buffer.capacity();

        {
            let mut worker = writer.worker_buffer();

            // Empty finish_into is a no-op
            reusable.finish_into(&mut worker).unwrap();

            reusable
                .add(10, ":entity/type", EdnValue::Keyword(":type/function"))
                .unwrap();
            reusable
                .add(10, ":symbol/name", EdnValue::String("alpha"))
                .unwrap();
            assert_eq!(reusable.fact_count(), 2);
            reusable.finish_into(&mut worker).unwrap();

            assert!(reusable.is_empty());
            assert_eq!(reusable.fact_count(), 0);
            assert!(reusable.buffer.capacity() >= initial_cap);

            reusable
                .add(20, ":symbol/name", EdnValue::String("beta"))
                .unwrap();
            reusable.finish_into(&mut worker).unwrap();

            worker.flush().unwrap();
        }

        let stats = writer.finish().unwrap();
        assert_eq!(stats.lines_written, 2);

        let mut oneshot_1 = TransactionBuilder::new();
        oneshot_1
            .add(10, ":entity/type", EdnValue::Keyword(":type/function"))
            .unwrap();
        oneshot_1
            .add(10, ":symbol/name", EdnValue::String("alpha"))
            .unwrap();

        let mut oneshot_2 = TransactionBuilder::new();
        oneshot_2
            .add(20, ":symbol/name", EdnValue::String("beta"))
            .unwrap();

        let expected = format!("{}\n{}\n", oneshot_1.finish(), oneshot_2.finish());
        let actual = String::from_utf8(
            sink.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .unwrap();
        assert_eq!(actual, expected);
    }
}
