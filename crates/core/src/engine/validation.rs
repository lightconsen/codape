//! Structured-output validation: the verdict, and the validator that
//! produces it.
//!
//! Split out of the engine monolith (§6.5).

// ─── Structured Output Validation ───────────────────────────────────────────

/// Result of validating output against a JSON schema.
#[derive(Debug, Clone)]
pub enum ValidationResult {
    /// Output is valid according to the schema.
    Valid(serde_json::Value),
    /// Output is invalid — contains the error and retry count.
    Invalid {
        /// Validation error message.
        error: String,
        /// How many times this output has been retried.
        retries: u32,
    },
}

/// Validates structured output against a JSON schema.
///
/// Supports: type checking, required fields, enum constraints,
/// and nested object validation.
#[derive(Debug, Clone)]
pub struct StructuredOutputValidator {
    pub(super) schema: serde_json::Value,
    pub(super) max_retries: u32,
}

impl StructuredOutputValidator {
    /// Create a new validator with the given schema.
    #[must_use]
    pub const fn new(schema: serde_json::Value) -> Self {
        Self {
            schema,
            max_retries: 3,
        }
    }

    /// Set the maximum number of retries for invalid output.
    #[must_use]
    pub const fn with_max_retries(mut self, max: u32) -> Self {
        self.max_retries = max;
        self
    }

    /// Validate output against the schema.
    #[must_use]
    pub fn validate(&self, output: &str, retries: u32) -> ValidationResult {
        if retries >= self.max_retries {
            return ValidationResult::Invalid {
                error: format!("max retries ({}) exceeded", self.max_retries),
                retries,
            };
        }

        let value: serde_json::Value = match serde_json::from_str(output) {
            Ok(v) => v,
            Err(e) => {
                return ValidationResult::Invalid {
                    error: format!("invalid JSON: {e}"),
                    retries,
                };
            }
        };

        match Self::validate_value(&value, &self.schema) {
            Ok(()) => ValidationResult::Valid(value),
            Err(error) => ValidationResult::Invalid { error, retries },
        }
    }

    /// Recursively validate a JSON value against a schema.
    pub(super) fn validate_value(
        value: &serde_json::Value,
        schema: &serde_json::Value,
    ) -> Result<(), String> {
        let Some(schema_obj) = schema.as_object() else {
            return Ok(());
        };

        // Type check
        if let Some(expected_type) = schema_obj.get("type")
            && let Some(type_str) = expected_type.as_str()
        {
            Self::check_type(value, type_str)?;
        }

        // Enum check
        if let Some(enum_values) = schema_obj.get("enum")
            && let Some(arr) = enum_values.as_array()
            && !arr.contains(value)
        {
            return Err(format!("value not in enum: {value}"));
        }

        // Object required fields
        if let Some(properties) = schema_obj.get("properties")
            && let Some(props) = properties.as_object()
            && let Some(obj) = value.as_object()
        {
            for (key, prop_schema) in props {
                if let Some(val) = obj.get(key) {
                    Self::validate_value(val, prop_schema)?;
                }
            }
        }

        // Required fields check
        if let Some(required) = schema_obj.get("required")
            && let Some(arr) = required.as_array()
            && let Some(obj) = value.as_object()
        {
            for field in arr {
                if let Some(field_str) = field.as_str()
                    && !obj.contains_key(field_str)
                {
                    return Err(format!("missing required field: {field_str}"));
                }
            }
        }

        Ok(())
    }

    /// Check if a value matches the expected JSON type.
    pub(super) fn check_type(value: &serde_json::Value, expected: &str) -> Result<(), String> {
        let actual = match value {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "array",
            serde_json::Value::Object(_) => "object",
        };
        if actual != expected {
            return Err(format!("expected type '{expected}', got '{actual}'"));
        }
        Ok(())
    }

    /// Generate a retry instruction message for the model.
    #[must_use]
    pub fn retry_instruction(&self, error: &str) -> String {
        format!(
            "Your previous response did not match the required JSON schema. Error: {error}. Please respond with ONLY valid JSON matching the schema."
        )
    }
}
