//! `indexer` plugin library: keeps chosen folders searchable by meaning.
//!
//! - [`config`] — operator env (roots, extensions, excludes, interval);
//! - [`extract`] — text out of md/txt/html/pdf/… files;
//! - [`chunk`] — paragraph-aware chunks with overlap;
//! - [`state`] — what is indexed (path → mtime, size, chunk count);
//! - [`kernel`] — calls to `vector-db` + test fake;
//! - [`engine`] — scan, search, status.

pub mod chunk;
pub mod config;
pub mod engine;
pub mod extract;
pub mod kernel;
pub mod state;
