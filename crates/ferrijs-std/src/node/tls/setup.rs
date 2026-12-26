//! Handshakes, on rustls.
//!
//! Whom to trust is the system's own answer unless the script names
//! authorities, which then replace it, as in Node.
//!
//! What a handshake goes by is made once for each set of options and kept with
//! the realm: reading keys and certificates costs more than a handshake, and a
//! session is only taken up again under what it was made with.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::sync::Arc;

use rquickjs::{Array, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};
use rustc_hash::FxHashMap;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::CertifiedKey;
use rustls::{
  CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, HandshakeKind, RootCertStore, ServerConfig,
  SignatureScheme, SupportedProtocolVersion,
};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector, TlsStream};

use super::certificate::{Top, key_of, key_parts, top};
use crate::buffer::Buffer;
use crate::node::net::Under;
use crate::node::{check, coded};
use crate::utils::native::native;
use crate::utils::raw::Engine;

fn provider() -> Arc<CryptoProvider> {
  CryptoProvider::get_default()
    .cloned()
    .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
}

/// Why a certificate or a handshake was refused, as Node names it.
#[derive(Clone, Debug)]
pub(in crate::node) struct Problem {
  code: String,
  message: String,
}

impl Problem {
  fn new(code: &str, message: impl Into<String>) -> Self {
    Self {
      code: code.to_owned(),
      message: message.into(),
    }
  }

  pub(in crate::node) fn into_js<'js>(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let error = crate::node::system_error::blank(ctx, &self.message)?;
    error.set("code", self.code)?;
    Ok(error.into_value())
  }
}

/// OpenSSL's names for what is wrong with a certificate, which scripts match.
fn explain(error: &rustls::Error, shown: Option<(&[u8], &[CertificateDer<'_>])>) -> Problem {
  let rustls::Error::InvalidCertificate(reason) = error else {
    return Problem::new("ERR_SSL_HANDSHAKE_FAILURE", error.to_string());
  };
  match reason {
    CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
      Problem::new("CERT_HAS_EXPIRED", "certificate has expired")
    },
    CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
      Problem::new("CERT_NOT_YET_VALID", "certificate is not yet valid")
    },
    CertificateError::Revoked => Problem::new("CERT_REVOKED", "certificate revoked"),
    CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => Problem::new(
      "ERR_TLS_CERT_ALTNAME_INVALID",
      "Hostname/IP does not match certificate's altnames",
    ),
    CertificateError::BadSignature => Problem::new("CERT_SIGNATURE_FAILURE", "certificate signature failure"),
    CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. } => {
      Problem::new("INVALID_PURPOSE", "unsuitable certificate purpose")
    },
    _ => match shown.map_or(Top::Leaf, |(leaf, chain)| top(leaf, chain)) {
      Top::OwnLeaf => Problem::new("DEPTH_ZERO_SELF_SIGNED_CERT", "self-signed certificate"),
      Top::Leaf => Problem::new(
        "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
        "unable to verify the first certificate",
      ),
      Top::OwnIssuer => Problem::new(
        "SELF_SIGNED_CERT_IN_CHAIN",
        "self-signed certificate in certificate chain",
      ),
      Top::Issuer => Problem::new(
        "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
        "unable to get local issuer certificate",
      ),
    },
  }
}

thread_local! {
  /// What the verifier found wrong in the handshake that is being polled. The
  /// configuration it belongs to is shared by many.
  static PROBLEM: RefCell<Option<Problem>> = const { RefCell::new(None) };
}

fn object_to(problem: Problem) {
  PROBLEM.set(Some(problem));
}

/// Run a handshake, and tell what its verifier objected to.
async fn watched<T>(handshake: impl Future<Output = T>) -> (T, Option<Problem>) {
  let mut handshake = std::pin::pin!(handshake);
  let mut found = None;
  let done = poll_fn(|cx| {
    PROBLEM.set(None);
    let polled = handshake.as_mut().poll(cx);
    if let Some(problem) = PROBLEM.take() {
      found = Some(problem);
    }
    polled
  })
  .await;
  (done, found)
}

/// Check that the other side has the key of its certificate where that is one
/// webpki cannot read, as those from before version 3. It is only asked where
/// the certificate itself is not to be believed anyway.
fn has_key(
  message: &[u8],
  certificate: &CertificateDer<'_>,
  signature: &DigitallySignedStruct,
) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
  let wrong = |reason| rustls::Error::InvalidCertificate(reason);
  let (algorithm, key) = key_parts(certificate).ok_or_else(|| wrong(CertificateError::BadEncoding))?;
  let known = provider().signature_verification_algorithms;
  let fits = known
    .mapping
    .iter()
    .filter(|(scheme, _)| *scheme == signature.scheme)
    .flat_map(|(_, algorithms)| algorithms.iter())
    .filter(|known| known.public_key_alg_id().as_ref() == algorithm);
  for algorithm in fits {
    if algorithm.verify_signature(key, message, signature.signature()).is_ok() {
      return Ok(HandshakeSignatureValid::assertion());
    }
  }
  Err(wrong(CertificateError::BadSignature))
}

#[derive(Debug)]
struct Verifier {
  inner: Arc<dyn ServerCertVerifier>,
  /// The authorities the script named. One may be the server's own
  /// certificate, which no chain leads up to.
  named: Vec<CertificateDer<'static>>,
  reject: bool,
}

impl Verifier {
  fn verify(
    &self,
    leaf: &CertificateDer<'_>,
    chain: &[CertificateDer<'_>],
    name: &ServerName<'_>,
    ocsp: &[u8],
    now: UnixTime,
  ) -> std::result::Result<(), rustls::Error> {
    let Err(error) = self.inner.verify_server_cert(leaf, chain, name, ocsp, now) else {
      return Ok(());
    };
    let rustls::Error::InvalidCertificate(reason) = &error else {
      return Err(error);
    };
    if self.named.is_empty() {
      return Err(error);
    }
    let wrong_name = matches!(
      reason,
      CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
    );
    // Node's own rule for names is applied once the handshake is over: it goes
    // by the subject where there is no other name. The chain is known to hold by
    // the time this is what is wrong, which the system's verifier promises
    // nothing of: there the name has to be right by its rule as well.
    if wrong_name {
      return Ok(());
    }
    // Its dates have been looked at by the time this is what is wrong.
    let is_authority =
      matches!(reason, CertificateError::Other(other) if format!("{other:?}").contains("CaUsedAsEndEntity"));
    if is_authority && self.named.iter().any(|named| named.as_ref() == leaf.as_ref()) {
      return Ok(());
    }
    Err(error)
  }
}

impl ServerCertVerifier for Verifier {
  fn verify_server_cert(
    &self,
    leaf: &CertificateDer<'_>,
    chain: &[CertificateDer<'_>],
    name: &ServerName<'_>,
    ocsp: &[u8],
    now: UnixTime,
  ) -> std::result::Result<ServerCertVerified, rustls::Error> {
    if let Err(error) = self.verify(leaf, chain, name, ocsp, now) {
      object_to(explain(&error, Some((leaf, chain))));
      if self.reject {
        return Err(error);
      }
    }
    Ok(ServerCertVerified::assertion())
  }

  // Never waived: without them the other side has shown nothing at all.
  fn verify_tls12_signature(
    &self,
    message: &[u8],
    certificate: &CertificateDer<'_>,
    signature: &DigitallySignedStruct,
  ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    let checked = self.inner.verify_tls12_signature(message, certificate, signature);
    if checked.is_err() && !self.reject {
      return has_key(message, certificate, signature);
    }
    checked
  }

  fn verify_tls13_signature(
    &self,
    message: &[u8],
    certificate: &CertificateDer<'_>,
    signature: &DigitallySignedStruct,
  ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    let checked = self.inner.verify_tls13_signature(message, certificate, signature);
    if checked.is_err() && !self.reject {
      return has_key(message, certificate, signature);
    }
    checked
  }

  fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
    self.inner.supported_verify_schemes()
  }
}

/// Asks a client for its certificate, and believes one that does not hold where
/// the script wants to judge for itself.
#[derive(Debug)]
struct Clients {
  /// None where no authority is named, by which nothing can hold.
  inner: Option<Arc<dyn ClientCertVerifier>>,
  reject: bool,
}

impl ClientCertVerifier for Clients {
  fn client_auth_mandatory(&self) -> bool {
    self.reject
  }

  fn root_hint_subjects(&self) -> &[DistinguishedName] {
    self.inner.as_ref().map_or(&[], |inner| inner.root_hint_subjects())
  }

  fn verify_client_cert(
    &self,
    leaf: &CertificateDer<'_>,
    chain: &[CertificateDer<'_>],
    now: UnixTime,
  ) -> std::result::Result<ClientCertVerified, rustls::Error> {
    let checked = match &self.inner {
      Some(inner) => inner.verify_client_cert(leaf, chain, now),
      None => Err(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer)),
    };
    if let Err(error) = checked {
      object_to(explain(&error, Some((leaf, chain))));
      if self.reject {
        return Err(error);
      }
    }
    Ok(ClientCertVerified::assertion())
  }

  // Never waived, as in `Verifier`.
  fn verify_tls12_signature(
    &self,
    message: &[u8],
    certificate: &CertificateDer<'_>,
    signature: &DigitallySignedStruct,
  ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    let known = provider().signature_verification_algorithms;
    let checked = rustls::crypto::verify_tls12_signature(message, certificate, signature, &known);
    if checked.is_err() && !self.reject {
      return has_key(message, certificate, signature);
    }
    checked
  }

  fn verify_tls13_signature(
    &self,
    message: &[u8],
    certificate: &CertificateDer<'_>,
    signature: &DigitallySignedStruct,
  ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    let known = provider().signature_verification_algorithms;
    let checked = rustls::crypto::verify_tls13_signature(message, certificate, signature, &known);
    if checked.is_err() && !self.reject {
      return has_key(message, certificate, signature);
    }
    checked
  }

  fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
    provider().signature_verification_algorithms.supported_schemes()
  }
}

/// One side of a handshake, ready to be made.
pub(in crate::node) enum Setup<'js> {
  Client(Arc<ClientConfig>, ServerName<'static>),
  /// With what a script chooses another context by, for the name a client asks
  /// for: `(name, done)`.
  Server(Arc<ServerConfig>, Option<Function<'js>>),
}

/// What a handshake settled.
pub(in crate::node) struct Settled {
  problem: Option<Problem>,
  protocol: Option<&'static str>,
  cipher: Option<String>,
  alpn: Option<Vec<u8>>,
  servername: Option<String>,
  certificates: Vec<Vec<u8>>,
  resumed: bool,
}

impl Settled {
  pub(in crate::node) fn into_js<'js>(self, ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    object.set("authorized", self.problem.is_none() && !self.certificates.is_empty())?;
    if let Some(problem) = self.problem {
      object.set("problem", problem.into_js(ctx)?)?;
    }
    object.set("protocol", self.protocol)?;
    object.set("cipher", self.cipher)?;
    object.set(
      "alpn",
      self.alpn.map(|name| String::from_utf8_lossy(&name).into_owned()),
    )?;
    object.set("servername", self.servername)?;
    let certificates = Array::new(ctx.clone())?;
    for (index, certificate) in self.certificates.into_iter().enumerate() {
      certificates.set(index, Buffer(certificate).into_js(ctx)?)?;
    }
    object.set("certificates", certificates)?;
    object.set("resumed", self.resumed)?;
    Ok(object)
  }
}

/// PEM text, bytes of it, or a list of either.
fn pem<'js>(ctx: &Ctx<'js>, options: &Object<'js>, name: &str) -> Result<Vec<Vec<u8>>> {
  let value: Value<'js> = options.get(name)?;
  if !check::truthy(&value)? {
    return Ok(Vec::new());
  }
  if let Some(list) = value.as_array() {
    return list
      .iter::<Value<'js>>()
      .map(|value| pem_bytes(ctx, &value?, name))
      .collect();
  }
  Ok(vec![pem_bytes(ctx, &value, name)?])
}

fn pem_bytes<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Vec<u8>> {
  match value.as_string() {
    Some(text) => Ok(text.to_string()?.into_bytes()),
    None => crate::node::bytes::buffer_source_bytes(ctx, value).map_err(|_| {
      ctx.catch();
      let expected = "of type string or an instance of Buffer, TypedArray, or DataView";
      check::invalid_type(ctx, &format!("options.{name}"), expected, value)
    }),
  }
}

/// The private keys, unlocked. Each may be in an object that has its passphrase as
/// well.
fn keys<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Vec<Vec<u8>>> {
  let (value, shared): (Value<'js>, Value<'js>) = (options.get("key")?, options.get("passphrase")?);
  if !check::truthy(&value)? {
    return Ok(Vec::new());
  }
  let one = |mut value: Value<'js>| -> Result<Vec<u8>> {
    let mut opens = shared.clone();
    if let Some(object) = value.as_object()
      && object.contains_key("pem")?
    {
      let (pem, own): (Value<'js>, Value<'js>) = (object.get("pem")?, object.get("passphrase")?);
      if !own.is_undefined() {
        opens = own;
      }
      value = pem;
    }
    let bytes = pem_bytes(ctx, &value, "key")?;
    let opens = if opens.is_undefined() || opens.is_null() {
      None
    } else {
      Some(pem_bytes(ctx, &opens, "passphrase")?)
    };
    unlocked(ctx, bytes, opens.as_deref())
  };
  if let Some(list) = value.as_array() {
    return list.iter::<Value<'js>>().map(|value| one(value?)).collect();
  }
  Ok(vec![one(value)?])
}

#[cfg(feature = "crypto")]
fn unlocked(ctx: &Ctx<'_>, key: Vec<u8>, passphrase: Option<&[u8]>) -> Result<Vec<u8>> {
  Ok(crate::node::crypto::keys::unlock(&key, passphrase, ctx)?.unwrap_or(key))
}

/// What opens one is part of `node:crypto`, so without that it stays as it is.
#[cfg(not(feature = "crypto"))]
#[allow(clippy::unnecessary_wraps)] // As the one that can fail.
fn unlocked(_: &Ctx<'_>, key: Vec<u8>, _: Option<&[u8]>) -> Result<Vec<u8>> {
  Ok(key)
}

fn bad_pem(ctx: &Ctx<'_>, what: &str) -> rquickjs::Error {
  coded(
    ctx,
    "Error",
    "ERR_OSSL_PEM_NO_START_LINE",
    &format!("no usable {what} in the PEM given"),
  )
}

fn certificates(ctx: &Ctx<'_>, texts: &[Vec<u8>]) -> Result<Vec<CertificateDer<'static>>> {
  let mut found = Vec::new();
  for text in texts {
    let before = found.len();
    for certificate in CertificateDer::pem_slice_iter(text) {
      found.push(certificate.map_err(|_| bad_pem(ctx, "certificate"))?);
    }
    if found.len() == before {
      return Err(bad_pem(ctx, "certificate"));
    }
  }
  Ok(found)
}

/// What a script asks of a handshake, read and checked but not yet made
/// anything of.
struct Wanted {
  ca: Vec<Vec<u8>>,
  cert: Vec<Vec<u8>>,
  key: Vec<Vec<u8>>,
  versions: Vec<&'static SupportedProtocolVersion>,
  alpn: Vec<Vec<u8>>,
  reject: bool,
  request: bool,
  /// By their standard names; all of them where none is named.
  ciphers: Vec<String>,
}

/// The names of `ALPNProtocols`: a list, or each with its length before it.
pub(super) fn alpn<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Vec<Vec<u8>>> {
  let given: Value<'js> = options.get("ALPNProtocols")?;
  let one = |bytes: Vec<u8>, at: usize, value: &Value<'js>| match bytes.len() {
    0 => {
      let name = format!("protocols[{at}]");
      let reason = "must be a non-empty string";
      Err(check::invalid_value(ctx, "TypeError", &name, value, reason))
    },
    length if length > 255 => {
      let message = format!(
        "The byte length of the protocol at index {at} exceeds the maximum length. It must be <= 255. Received {length}"
      );
      Err(coded(ctx, "RangeError", "ERR_OUT_OF_RANGE", &message))
    },
    _ => Ok(bytes),
  };
  if let Some(list) = given.as_array() {
    let mut names = Vec::with_capacity(list.len());
    for (at, item) in list.iter::<Value<'js>>().enumerate() {
      let item = item?;
      let bytes = if item.is_string() {
        crate::node::render::text_of(&item)?.into_bytes()
      } else {
        crate::node::bytes::buffer_source_bytes(ctx, &item)?
      };
      names.push(one(bytes, at, &item)?);
    }
    return Ok(names);
  }
  if !given.is_object() {
    return Ok(Vec::new());
  }
  let bytes = crate::node::bytes::buffer_source_bytes(ctx, &given)?;
  let mut rest = &bytes[..];
  let mut names = Vec::new();
  while let Some((&length, after)) = rest.split_first() {
    let name = after.get(..usize::from(length)).filter(|name| !name.is_empty());
    let Some(name) = name else {
      let reason = "is not a valid list of protocols";
      return Err(check::invalid_value(ctx, "TypeError", "ALPNProtocols", &given, reason));
    };
    names.push(name.to_vec());
    rest = &after[name.len()..];
  }
  Ok(names)
}

/// The ciphers a list in OpenSSL's language leaves. It has words for whole
/// kinds of them, and with one of those in it nothing here is left out.
fn ciphers<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Vec<String>> {
  let given: Value<'js> = options.get("ciphers")?;
  if given.is_undefined() || given.is_null() {
    return Ok(Vec::new());
  }
  check::string(ctx, &given, "options.ciphers")?;
  let text = crate::node::render::text_of(&given)?;
  let mut named = Vec::new();
  let mut is_open = false;
  for word in text.split([':', ',', ' ']).filter(|word| !word.is_empty()) {
    let known = super::CIPHERS
      .iter()
      .find(|(standard, name)| word.eq_ignore_ascii_case(name) || word.eq_ignore_ascii_case(standard));
    match known {
      Some((standard, _)) => named.push((*standard).to_owned()),
      None if word.starts_with(['!', '-', '+', '@']) => {},
      // The name of one that is not spoken here is no kind.
      None => is_open |= !word.contains('-') && !word.contains('_'),
    }
  }
  if is_open {
    return Ok(Vec::new());
  }
  if named.is_empty() {
    let message = "error:0A0000B9:SSL routines::no cipher match";
    return Err(coded(ctx, "Error", "ERR_SSL_NO_CIPHER_MATCH", message));
  }
  // Those of TLS 1.3 are a list of their own, which is whole unless one of
  // them is named.
  if !named.iter().any(|name| is_of_13(name)) {
    named.extend(
      super::CIPHERS
        .iter()
        .filter(|(standard, _)| is_of_13(standard))
        .map(|(standard, _)| (*standard).to_owned()),
    );
  }
  Ok(named)
}

fn is_of_13(cipher: &str) -> bool {
  !cipher.contains("_WITH_")
}

impl Wanted {
  fn read<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Self> {
    if check::truthy(&options.get("pfx")?)? {
      let message = "The feature tls options.pfx is unavailable on the current platform";
      return Err(coded(ctx, "Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message));
    }
    let flag = |name: &str| options.get::<_, Value<'js>>(name).map(|value| value.as_bool());
    Ok(Self {
      ca: pem(ctx, options, "ca")?,
      cert: pem(ctx, options, "cert")?,
      key: keys(ctx, options)?,
      versions: versions(ctx, options)?,
      alpn: alpn(ctx, options)?,
      reject: flag("rejectUnauthorized")? != Some(false),
      request: check::truthy(&options.get("requestCert")?)?,
      ciphers: ciphers(ctx, options)?,
    })
  }

  /// All of it, one after the other and each with its length, so that two that
  /// differ never read alike.
  fn name(&self) -> Vec<u8> {
    let mut name = vec![
      u8::from(self.reject) | u8::from(self.request) << 1,
      self.versions.iter().fold(0, |bits, version| {
        bits | if **version == rustls::version::TLS13 { 2 } else { 1 }
      }),
    ];
    let ciphers: Vec<Vec<u8>> = self.ciphers.iter().map(|name| name.clone().into_bytes()).collect();
    for list in [&self.ca, &self.cert, &self.key, &self.alpn, &ciphers] {
      name.extend_from_slice(&list.len().to_le_bytes());
      for item in list {
        name.extend_from_slice(&item.len().to_le_bytes());
        name.extend_from_slice(item);
      }
    }
    name
  }

  fn identity(&self, ctx: &Ctx<'_>) -> Result<Option<Arc<Identity>>> {
    let chain = certificates(ctx, &self.cert)?;
    let Some(key) = self.key.first() else {
      return Ok(None);
    };
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|_| bad_pem(ctx, "private key"))?;
    let Some(leaf) = chain.first() else {
      return Ok(None);
    };
    let signs = provider()
      .key_provider
      .load_private_key(key)
      .map_err(|error| refused(ctx, error))?;
    // Compared as they stand: webpki does not read a certificate from before
    // version 3, which the other side may take all the same.
    if let (Some(own), Some(shown)) = (signs.public_key(), key_of(leaf))
      && own.as_ref() != shown
    {
      let message = "error:05800074:x509 certificate routines::key values mismatch";
      return Err(coded(ctx, "Error", "ERR_OSSL_X509_KEY_VALUES_MISMATCH", message));
    }
    Ok(Some(Arc::new(Identity(Arc::new(CertifiedKey::new(chain, signs))))))
  }

  /// The provider, with the ciphers that are wanted alone.
  fn provider(&self) -> Arc<CryptoProvider> {
    let mut all = provider();
    if !self.ciphers.is_empty() {
      Arc::make_mut(&mut all).cipher_suites.retain(|suite| {
        let name = suite.suite().as_str().unwrap_or_default().replace("TLS13_", "TLS_");
        self.ciphers.contains(&name)
      });
    }
    all
  }

  fn client(&self, ctx: &Ctx<'_>) -> Result<ClientConfig> {
    let provider = self.provider();
    let named = certificates(ctx, &self.ca)?;
    let inner: Arc<dyn ServerCertVerifier> = if named.is_empty() {
      Arc::new(rustls_platform_verifier::Verifier::new(Arc::clone(&provider)).map_err(|error| refused(ctx, error))?)
    } else {
      WebPkiServerVerifier::builder_with_provider(roots(&named), Arc::clone(&provider))
        .build()
        .map_err(|error| refused(ctx, error))?
    };
    let verifier = Verifier {
      inner,
      named,
      reject: self.reject,
    };
    let builder = ClientConfig::builder_with_provider(provider)
      .with_protocol_versions(&self.versions)
      .map_err(|error| refused(ctx, error))?
      .dangerous()
      .with_custom_certificate_verifier(Arc::new(verifier));
    let mut config = match self.identity(ctx)? {
      Some(identity) => builder.with_client_cert_resolver(identity),
      None => builder.with_no_client_auth(),
    };
    config.alpn_protocols.clone_from(&self.alpn);
    // A client that can do with HTTP/1.1 leaves HTTP/2 to `node:http2`, which does not
    // speak it here, and most servers would choose it.
    if self.alpn.iter().any(|name| name == b"http/1.1") {
      config.alpn_protocols.retain(|name| name != b"h2");
    }
    if !self.reject {
      // Nothing is verified when a session is taken up again, and one that
      // was not to be believed would pass for one that was.
      config.resumption = rustls::client::Resumption::disabled();
    }
    Ok(config)
  }

  fn server(&self, ctx: &Ctx<'_>) -> Result<ServerConfig> {
    let provider = self.provider();
    let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
      .with_protocol_versions(&self.versions)
      .map_err(|error| refused(ctx, error))?;
    let builder = if self.request {
      let named = certificates(ctx, &self.ca)?;
      let inner = if named.is_empty() {
        None
      } else {
        let clients = WebPkiClientVerifier::builder_with_provider(roots(&named), provider);
        Some(clients.build().map_err(|error| refused(ctx, error))?)
      };
      builder.with_client_cert_verifier(Arc::new(Clients {
        inner,
        reject: self.reject,
      }))
    } else {
      builder.with_no_client_auth()
    };
    let mut config = match self.identity(ctx)? {
      Some(identity) => builder.with_cert_resolver(identity),
      // Without one of its own it depends on what is chosen for a name.
      None => builder.with_cert_resolver(Arc::new(Nothing)),
    };
    config.alpn_protocols.clone_from(&self.alpn);
    if self.request && !self.reject {
      // As for a client that rejects nothing.
      config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    }
    Ok(config)
  }
}

/// A server that has no certificate.
#[derive(Debug)]
struct Nothing;

impl rustls::server::ResolvesServerCert for Nothing {
  fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
    None
  }
}

/// What the realm has made already.
#[derive(Default)]
struct Made {
  clients: RefCell<FxHashMap<Vec<u8>, Arc<ClientConfig>>>,
  servers: RefCell<FxHashMap<Vec<u8>, Arc<ServerConfig>>>,
}

// SAFETY: holds no value of the engine's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Made {
  type Changed<'to> = Made;
}

/// The one of that name, made if it is the first. Few are ever in use at once:
/// a script that makes up new ones all the time does not pile them up.
fn kept<T>(
  ctx: &Ctx<'_>,
  place: impl Fn(&Made) -> &RefCell<FxHashMap<Vec<u8>, Arc<T>>>,
  wanted: &Wanted,
  make: impl FnOnce() -> Result<T>,
) -> Result<Arc<T>> {
  const MOST: usize = 64;
  if ctx.userdata::<Made>().is_none() {
    crate::utils::userdata::keep(ctx, Made::default());
  }
  let name = wanted.name();
  let known = ctx
    .userdata::<Made>()
    .and_then(|made| place(&made).borrow().get(&name).cloned());
  if let Some(known) = known {
    return Ok(known);
  }
  let new = Arc::new(make()?);
  if let Some(made) = ctx.userdata::<Made>() {
    let mut all = place(&made).borrow_mut();
    if all.len() >= MOST {
      all.clear();
    }
    all.insert(name, Arc::clone(&new));
  }
  Ok(new)
}

/// The certificate this side has, and its key.
#[derive(Debug)]
struct Identity(Arc<CertifiedKey>);

impl rustls::server::ResolvesServerCert for Identity {
  fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
    Some(Arc::clone(&self.0))
  }
}

impl rustls::client::ResolvesClientCert for Identity {
  fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
    Some(Arc::clone(&self.0))
  }

  fn has_certs(&self) -> bool {
    true
  }
}

fn versions<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Vec<&'static SupportedProtocolVersion>> {
  let bound = |name: &str, default: u8| -> Result<u8> {
    Ok(match options.get::<_, Option<String>>(name)?.as_deref() {
      None => default,
      // The two before are not spoken here, so a range that reaches down to
      // them starts at the first that is.
      Some("TLSv1" | "TLSv1.1") if name == "minVersion" => 2,
      Some("TLSv1.2") => 2,
      Some("TLSv1.3") => 3,
      Some(other) => {
        return Err(coded(
          ctx,
          "TypeError",
          "ERR_TLS_INVALID_PROTOCOL_VERSION",
          &format!("\"{other}\" is not a valid {name} TLS protocol version"),
        ));
      },
    })
  };
  let (from, to) = (bound("minVersion", 2)?, bound("maxVersion", 3)?);
  let mut versions = Vec::new();
  if from <= 3 && to >= 3 {
    versions.push(&rustls::version::TLS13);
  }
  if from <= 2 {
    versions.push(&rustls::version::TLS12);
  }
  Ok(versions)
}

fn refused(ctx: &Ctx<'_>, error: impl std::fmt::Display) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_SSL_INVALID_CONFIGURATION", &error.to_string())
}

fn server_config<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Arc<ServerConfig>> {
  let wanted = Wanted::read(ctx, options)?;
  kept(ctx, |made| &made.servers, &wanted, || wanted.server(ctx))
}

/// Make what `options` ask for, to find out now what is wrong with them.
pub(super) fn try_out<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<()> {
  let wanted = Wanted::read(ctx, options)?;
  certificates(ctx, &wanted.ca)?;
  wanted.identity(ctx)?;
  Ok(())
}

/// The certificate this side shows, where it has one.
pub(super) fn own_certificate<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Option<Vec<u8>>> {
  let chain = certificates(ctx, &pem(ctx, options, "cert")?)?;
  Ok(chain.first().map(|leaf| leaf.to_vec()))
}

impl<'js> Setup<'js> {
  /// The side that is spoken to, `choose` being what other contexts are asked
  /// of by name.
  pub(super) fn server(ctx: &Ctx<'js>, options: &Object<'js>, choose: Option<Function<'js>>) -> Result<Self> {
    Ok(Self::Server(server_config(ctx, options)?, choose))
  }

  /// The side that speaks first, to `host`. An address is checked and, as the
  /// protocol has it, never asked for.
  pub(super) fn client(ctx: &Ctx<'js>, options: &Object<'js>, host: String) -> Result<Self> {
    let wanted = Wanted::read(ctx, options)?;
    let config = kept(ctx, |made| &made.clients, &wanted, || wanted.client(ctx))?;
    // What no certificate can be for is no reason to throw: the host is not found,
    // or whoever answers for it is not believed.
    let name = ServerName::try_from(host)
      .unwrap_or_else(|_| ServerName::IpAddress(std::net::IpAddr::from(std::net::Ipv4Addr::UNSPECIFIED).into()));
    Ok(Self::Client(config, name))
  }

  pub(in crate::node) async fn shake(
    self,
    ctx: &Ctx<'js>,
    stream: Under,
  ) -> std::result::Result<(TlsStream<Under>, Settled), Failure<'js>> {
    let failed = |error: &std::io::Error| match error.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
      Some(error) => explain(error, None),
      None => Problem::new(
        "ECONNRESET",
        "Client network socket disconnected before secure TLS connection was established",
      ),
    };
    let (stream, problem) = match self {
      Self::Client(config, name) => {
        let (made, problem) = watched(TlsConnector::from(config).connect(name, stream)).await;
        match made {
          Ok(stream) => (TlsStream::Client(stream), problem),
          Err(error) => return Err(Failure::Ours(problem.unwrap_or_else(|| failed(&error)))),
        }
      },
      Self::Server(mut config, choose) => {
        let hello = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
          .await
          .map_err(|error| Failure::Ours(failed(&error)))?;
        let name = hello.client_hello().server_name().map(str::to_owned);
        if let (Some(choose), Some(name)) = (choose, name)
          && let Some(chosen) = choice(ctx, &choose, &name).await.map_err(Failure::Theirs)?
        {
          config = chosen;
        }
        let (made, problem) = watched(hello.into_stream(config)).await;
        match made {
          Ok(stream) => (TlsStream::Server(stream), problem),
          Err(error) => return Err(Failure::Ours(problem.unwrap_or_else(|| failed(&error)))),
        }
      },
    };
    let servername = match &stream {
      TlsStream::Server(stream) => stream.get_ref().1.server_name().map(str::to_owned),
      TlsStream::Client(_) => None,
    };
    let (_, common) = stream.get_ref();
    let settled = Settled {
      problem,
      protocol: common.protocol_version().map(|version| match version {
        rustls::ProtocolVersion::TLSv1_2 => "TLSv1.2",
        _ => "TLSv1.3",
      }),
      cipher: common
        .negotiated_cipher_suite()
        .and_then(|suite| suite.suite().as_str().map(|name| name.replace("TLS13_", "TLS_"))),
      alpn: common.alpn_protocol().map(<[u8]>::to_vec),
      servername,
      certificates: common
        .peer_certificates()
        .unwrap_or_default()
        .iter()
        .map(|certificate| certificate.to_vec())
        .collect(),
      resumed: common.handshake_kind() == Some(HandshakeKind::Resumed),
    };
    Ok((stream, settled))
  }
}

/// Why there was no handshake: something of ours, or what a script's own
/// function said or threw.
pub(in crate::node) enum Failure<'js> {
  Ours(Problem),
  Theirs(Value<'js>),
}

impl<'js> Failure<'js> {
  pub(in crate::node) fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    match self {
      Self::Ours(problem) => problem.into_js(ctx),
      Self::Theirs(error) => Ok(error),
    }
  }
}

/// Ask a script which context is for `name`: `(name, (error, context) => {})`.
async fn choice<'js>(
  ctx: &Ctx<'js>,
  choose: &Function<'js>,
  name: &str,
) -> std::result::Result<Option<Arc<ServerConfig>>, Value<'js>> {
  let caught = |error| crate::utils::native::caught(ctx, error).unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
  crate::background::turn(ctx).await;
  let asked = (|| -> Result<rquickjs::Promise<'js>> {
    let (promise, resolve, reject) = Engine::new(ctx).promise()?;
    let held = [resolve.into_value(ctx), reject.into_value(ctx)];
    let done = native(ctx, "", 2, &held, |call| {
      let error = call.arg(0);
      let failed = check::truthy(&error)?;
      let (settle, with) = if failed { (1, error) } else { (0, call.arg(1)) };
      crate::utils::native::apply(&call.held(settle), &call.undefined()?, &[with])
    })?;
    choose.call::<_, Value<'js>>((name, done))?;
    promise.into_value(ctx).get()
  })();
  let answer = match asked {
    Ok(promise) => promise.into_future::<Value<'js>>().await,
    Err(error) => Err(error),
  };
  let chosen = answer.and_then(|context| {
    if !check::truthy(&context)? {
      return Ok(None);
    }
    match super::options_of(&context)? {
      Some(options) => server_config(ctx, &options).map(Some),
      None => Err(coded(
        ctx,
        "TypeError",
        "ERR_TLS_INVALID_CONTEXT",
        "tlsSocket is not a valid context",
      )),
    }
  });
  chosen.map_err(caught)
}

fn roots(named: &[CertificateDer<'static>]) -> Arc<RootCertStore> {
  let mut roots = RootCertStore::empty();
  roots.add_parsable_certificates(named.iter().cloned());
  Arc::new(roots)
}
