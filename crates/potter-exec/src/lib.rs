//! potter's build engine (spec §9): inputs layers, OCI bases, the namespace executor,
//! sealing, export and image assembly.
#![forbid(unsafe_code)]

pub mod affected;
pub mod apt;
mod archive;
pub mod assemble;
pub mod attest;
pub mod base;
mod binds;
pub mod catalog_build;
pub mod chain;
pub mod composite;
pub mod egress;
mod error;
pub mod graph;
pub mod ingest;
pub mod inputs;
pub mod launcher;
mod listing;
pub mod merge;
pub mod ns;
pub mod oci_output;
pub mod publish;
pub mod rebase;
pub mod remote;
pub mod sandboxed;
pub mod schedule;
pub mod seal;
pub mod sonames;
pub mod stopgap;
pub mod tarball;
#[cfg(test)]
mod testing;
pub mod unpack;
pub mod vm;
pub mod write;

pub use error::{BuildError, RefusedBy};
