//! Search over stored mail. This step holds the query parser, the word
//! splitter and the in-memory index; nothing here reads mail, touches the
//! store, or logs.

pub mod index;
pub mod query;
pub mod words;

pub use query::{
    Date, Expr, Field, Flag, Folder, Query, QueryError, Span, SpanUnit, Term, Text, Unavailable,
    parse,
};
