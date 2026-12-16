//! Usenet acquisition (design.md Q158): NZB → NNTP → yEnc → PAR2 → unpack → the shared import.
//!
//! - [`nzb`] parses an indexer's NZB, refusing unsafe names and message ids.
//! - [`nntp`] fetches article bodies from the configured news servers (TLS, sign-in, limits).
//! - [`yenc`] decodes them and checks each part's CRC32.
//! - [`par2`] verifies the release and rebuilds damaged or missing slices.
//! - [`worker`] runs a `UsenetDownload` through those steps, resumably, and hands the finished
//!   files to the same import the torrent client's downloads use.

pub mod grab;
pub mod nntp;
pub mod nzb;
pub mod par2;
pub mod worker;
pub mod yenc;

#[cfg(test)]
pub(crate) mod mock_server;
#[cfg(test)]
mod worker_tests;
