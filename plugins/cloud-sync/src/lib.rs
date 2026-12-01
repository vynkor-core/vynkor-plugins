//! `cloud-sync` plugin library: the host ↔ remote leg for the D-13 `sync`
//! state. Pushes `sync_get_snapshot` to a WebDAV file or an S3-compatible
//! object, and pulls it back merging keys the host does not have (conflict:
//! host wins).
//!
//! - [`config`] — operator env;
//! - [`kernel`] — the call trait to other plugins (+ test fake);
//! - [`blob`] — snapshot envelope, ChaCha20-Poly1305 encryption;
//! - [`sigv4`] — AWS Signature V4 for S3 PUT/GET;
//! - [`remote`] — WebDAV / S3 requests over `network`'s `http_request`;
//! - [`engine`] — push / pull / status.

pub mod blob;
pub mod config;
pub mod engine;
pub mod kernel;
pub mod remote;
pub mod sigv4;
