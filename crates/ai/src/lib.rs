//! Provider contract and tolerant reading of model answers.

pub mod extract;
pub mod parse;

pub use extract::extract_json_object;
pub use parse::{AnswerError, parse_decision, parse_plan};
