//! Typed values stored next to a time.

use std::sync::Arc;

use serde_json::value::RawValue;

use crate::error::Error;

/// A value. Cloning is cheap: large variants are behind `Arc`.
#[derive(Clone, Debug)]
pub enum Value {
    None,
    Str(Arc<str>),
    Int(i64),
    /// Always finite.
    Float(f64),
    Bool(bool),
    /// JSON text, checked once when written.
    Json(Arc<RawValue>),
    Bytes(Arc<[u8]>),
}

impl Value {
    /// Checks and wraps JSON text.
    ///
    /// # Errors
    /// `InvalidArgument` when the text is not valid JSON.
    pub fn json(text: &str) -> Result<Self, Error> {
        let raw: Box<RawValue> = serde_json::from_str(text)
            .map_err(|e| Error::InvalidArgument(format!("invalid JSON value: {e}")))?;
        Ok(Self::Json(Arc::from(raw)))
    }

    /// # Errors
    /// `InvalidArgument` for NaN and infinities.
    pub fn float(f: f64) -> Result<Self, Error> {
        if f.is_finite() {
            Ok(Self::Float(f))
        } else {
            Err(Error::InvalidArgument("float values must be finite".into()))
        }
    }

    #[must_use]
    pub fn str(s: &str) -> Self {
        Self::Str(Arc::from(s))
    }

    /// Size counted against `value_max_bytes`.
    #[must_use]
    pub fn size(&self) -> usize {
        match self {
            Self::None | Self::Bool(_) => 0,
            Self::Int(_) | Self::Float(_) => 8,
            Self::Str(s) => s.len(),
            Self::Json(j) => j.get().len(),
            Self::Bytes(b) => b.len(),
        }
    }

    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Str(_) => "string",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Bool(_) => "bool",
            Self::Json(_) => "json",
            Self::Bytes(_) => "bytes",
        }
    }
}

impl PartialEq for Value {
    /// Same type and same content. JSON compares as text.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Json(a), Self::Json(b)) => a.get() == b.get(),
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructors_validate() {
        assert!(Value::json(r#"{"x":1}"#).is_ok());
        assert!(Value::json("{").is_err());
        assert!(Value::float(f64::NAN).is_err());
        assert!(Value::float(f64::INFINITY).is_err());
        assert_eq!(Value::json("[1, 2]").unwrap().size(), 6);
        assert_ne!(Value::Int(1), Value::Float(1.0));
        assert_eq!(Value::str("a"), Value::str("a"));
    }
}
