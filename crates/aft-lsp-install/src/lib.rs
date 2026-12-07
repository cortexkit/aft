//! Managed language server installation. The engine owns scheduling and publication.

pub mod cache_paths;
pub mod digest;
mod extract;
pub mod github;
pub mod http;
pub mod lease;
pub mod lock;
mod quarantine;
pub mod relevance;
pub mod tables;
pub mod validate;
pub mod version;
