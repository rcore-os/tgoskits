use std::{error::Error, num::ParseIntError, path::PathBuf};

/// Failures in configuration syntax, composition, or value validation.
///
/// `origin` identifies the input file when known. Field paths are logical paths,
/// not promises of source spans after deserialization or merging.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Invalid TOML syntax, retaining the parser's original span and cause.
    #[cfg(feature = "toml")]
    #[error("invalid TOML in {origin:?}: {source}")]
    Syntax {
        /// Path of the TOML input that failed to parse.
        origin: PathBuf,
        /// Parser error including the original source span.
        #[source]
        source: toml::de::Error,
    },
    /// A value could not be serialized or strictly deserialized.
    #[error("configuration type error at {field} ({origin:?}): {source}")]
    Type {
        /// Input file path when the value came from a named source.
        origin: Option<PathBuf>,
        /// Logical configuration field path that failed type conversion.
        field: String,
        /// Underlying serialization or strict-deserialization error.
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
    /// A field is not part of the selected configuration contract.
    #[error("unknown field {field} ({origin:?}); {hint:?}")]
    UnknownField {
        /// Input file path when the field came from a named source.
        origin: Option<PathBuf>,
        /// Logical path of the unrecognized field.
        field: String,
        /// Optional suggestion for replacing or renaming the field.
        hint: Option<&'static str>,
        /// Optional underlying deserialization error.
        #[source]
        source: Option<Box<dyn Error + Send + Sync>>,
    },
    /// A well-typed value violates a field's semantic rules.
    #[error("invalid {field}={value:?} ({origin:?}): expected {expected}")]
    InvalidValue {
        /// Input file path when the value came from a named source.
        origin: Option<PathBuf>,
        /// Logical field path whose value failed validation.
        field: String,
        /// Rendered invalid value.
        value: String,
        /// Description of the value constraint that was violated.
        expected: &'static str,
    },
    /// A process environment value is not Unicode.
    #[error("environment variable {field} is not Unicode: {source}")]
    Encoding {
        /// Name of the environment variable that was not valid Unicode.
        field: &'static str,
        /// Error returned while decoding the process environment value.
        #[source]
        source: std::env::VarError,
    },
    /// The winning environment input is not a representable unsigned integer.
    #[error("invalid numeric environment variable {field}={value:?}: {source}")]
    Number {
        /// Name of the numeric environment variable.
        field: &'static str,
        /// Raw environment string that was selected for parsing.
        value: String,
        /// Integer parsing failure.
        #[source]
        source: ParseIntError,
    },
    /// A rounded task allocation is outside the allocator's layout domain.
    #[error("invalid stack layout for {field}={value}: {source}")]
    StackLayout {
        /// Logical stack-size field whose rounded allocation failed.
        field: &'static str,
        /// Requested task stack size in bytes.
        value: usize,
        /// Allocator layout construction error.
        #[source]
        source: std::alloc::LayoutError,
    },
    /// The requested preset does not exist in the selected OS.
    #[error("preset {name:?} was not found ({origin:?})")]
    PresetNotFound {
        /// Optional file path from which the preset selector came.
        origin: Option<PathBuf>,
        /// Requested preset name that was not found.
        name: String,
    },
    /// Two explicit selectors or feature edits disagree.
    #[error("conflicting {field} ({origin:?}): {expected:?} versus {actual:?}")]
    SelectorConflict {
        /// Optional file path from which the selector came.
        origin: Option<PathBuf>,
        /// Selector or feature field with conflicting values.
        field: String,
        /// First explicit value selected for the field.
        expected: String,
        /// Conflicting value that was also selected.
        actual: String,
    },
    /// An input Schema cannot be assembled without violating its contract.
    #[cfg(all(feature = "schema", feature = "toml"))]
    #[error("invalid input Schema: {reason}")]
    Schema {
        /// Description of the schema invariant that could not be satisfied.
        reason: String,
    },
}

impl ConfigError {
    pub(crate) fn invalid(
        field: impl Into<String>,
        value: impl ToString,
        expected: &'static str,
    ) -> Self {
        Self::InvalidValue {
            origin: None,
            field: field.into(),
            value: value.to_string(),
            expected,
        }
    }
}
