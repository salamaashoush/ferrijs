//! Cryptography, for the Web Crypto API and for `node:crypto`.
//!
//! All of it is AWS-LC's, by the one crate that a host with TLS links already,
//! but for the few algorithms in `own`. Nothing here knows of a script except
//! `web`, which is the web's interface, and `jwk`.

pub(crate) mod cipher;
pub(crate) mod der;
pub(crate) mod digest;
pub(crate) mod envelope;
pub(crate) mod jwk;
pub(crate) mod kem;
pub(crate) mod own;
pub(crate) mod pair;
pub(crate) mod random;
pub(crate) mod running;
pub(crate) mod web;

pub use web::init;
