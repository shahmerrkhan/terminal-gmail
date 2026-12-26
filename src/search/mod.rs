//! Search over stored mail. This step holds the query parser, the word
//! splitter, the in-memory index, the query runner, and building, reconciling,
//! saving and loading the index. Only the runner reads
//! the store (conversation rows); nothing here logs query text.

pub mod build;
pub mod file;
pub mod index;
mod pack;
pub mod query;
pub mod run;
pub mod words;

#[cfg(test)]
mod reference;
#[cfg(test)]
mod same;

pub use query::{
    Date, Expr, Field, Flag, Folder, Query, QueryError, Span, SpanUnit, Term, Text, Unavailable,
    parse,
};
