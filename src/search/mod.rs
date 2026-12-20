//! Search over stored mail. This step holds the query parser, the word
//! splitter, the in-memory index and the query runner. Only the runner reads
//! the store (conversation rows); nothing here logs query text.

pub mod index;
pub mod query;
pub mod run;
pub mod words;

pub use query::{
    Date, Expr, Field, Flag, Folder, Query, QueryError, Span, SpanUnit, Term, Text, Unavailable,
    parse,
};
