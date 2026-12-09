//! Writing a query from a question in plain language, with a model the person runs or
//! pays for: a local server (Ollama, llama.cpp) or any service that speaks the OpenAI
//! chat API. No model ships with the app, and the feature is off until turned on.
//!
//! Only the schema is sent: names, types, keys and indexes of the tables that look
//! relevant to the question, and for document databases the field shapes found by
//! sampling. Rows never leave the machine. The answer is a query for the person to read;
//! nothing here runs it.

pub mod client;
pub mod context;
pub mod prompt;

pub use client::{Error, Provider};
pub use context::{Field, ForeignKey, Table, rank};
pub use prompt::{Dialect, extract, messages};
