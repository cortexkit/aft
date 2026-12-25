//! Speed and line-ending checks for the hashline edit surface.
//!
//! `performance` times tag computation and read rendering over a generated
//! 1 MiB file and enforces its limits in optimized test builds only.
//! `windows_path_crlf` checks CRLF files and Windows path spellings on every
//! host.

mod fixture;
mod performance;
mod windows_path_crlf;
