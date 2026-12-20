//! Search over stored mail. This step holds only the query parser; nothing
//! here reads mail, touches the store, or logs.

pub mod query;
pub mod words;

pub use query::{
    Date, Expr, Field, Flag, Folder, Query, QueryError, Span, SpanUnit, Term, Text, Unavailable,
    parse,
};
