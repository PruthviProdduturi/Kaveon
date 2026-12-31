use thiserror::Error;

#[derive(Debug, Error)]
pub enum KaveonError {
    #[error("storage: {0}")]
    Storage(String),

    #[error("execution: {0}")]
    Execution(String),

    #[error("Scalar sub-query has returned multiple rows")]
    ScalarSubqueryMultipleRows,

    #[error("invalid cast argument: {0}")]
    InvalidCastArgument(String),

    #[error("invalid literal: {0}")]
    InvalidLiteral(String),

    #[error("exceeded function memory limit: {0}")]
    FunctionMemoryLimit(String),

    #[error("missing argument: {0}")]
    MissingArgument(String),
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("type mismatch: {0}")]
    TypeMismatch(String),

    #[error("invalid function argument: {0}")]
    InvalidFunctionArgument(String),

    #[error("invalid parameter usage: {0}")]
    InvalidParameterUsage(String),

    #[error("ambiguous function call: {0}")]
    AmbiguousFunctionCall(String),

    /// The call has no registered overload for the supplied argument types.
    /// Kept distinct from runtime argument failures so the protocol can
    /// report Trino's stable FUNCTION_NOT_FOUND identity.
    #[error("function not found: {0}")]
    FunctionNotFound(String),

    /// Trino rejects an aggregate call whose argument contains another
    /// aggregate before physical planning begins.
    #[error("nested aggregation is not supported")]
    NestedAggregation,

    /// Trino SQL/JSON `JSON_VALUE` found a result it cannot convert to the
    /// requested scalar type. Kept distinct from malformed input so the
    /// Trino protocol can report its stable JSON_VALUE_RESULT_ERROR identity.
    #[error("JSON_VALUE_RESULT_ERROR: {0}")]
    JsonValueResultError(String),

    /// Trino SQL/JSON could not convert the input document to JSON. Kept
    /// distinct from a valid document whose selected result is incompatible.
    #[error("JSON_INPUT_CONVERSION_ERROR: {0}")]
    JsonInputConversionError(String),

    /// A malformed SQL/JSON path is rejected as a query syntax error by
    /// Trino before JSON_VALUE's ON ERROR action is evaluated.
    #[error("JSON_PATH_SYNTAX_ERROR: {0}")]
    JsonPathSyntaxError(String),

    #[error("execution: {0}")]
    MemoryLimit(String),

    #[error("column '{0}' cannot be resolved")]
    ColumnNotFound(String),

    #[error("sql: {0}")]
    Sql(String),

    #[error("arrow: {0}")]
    Arrow(#[from] arrow::error::ArrowError),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, KaveonError>;
