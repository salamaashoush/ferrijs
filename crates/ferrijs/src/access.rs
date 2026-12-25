//! What a script may do, asked from a function of the host.
//!
//! A function that reads a file, connects or starts a program for a script asks here
//! first, and passes the error on: it is the `PermissionDeniedError` a script gets
//! from everything else, with Node's `ERR_ACCESS_DENIED` for its code.

pub use ferrijs_std::permissions::{
  check_env, check_ffi, check_net, check_read, check_run, check_sys, check_write, container, throw_denied,
};
