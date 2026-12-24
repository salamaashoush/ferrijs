//! `node:tls` (`tls.js`): TLS over a socket of [`node:net`](super::net), on
//! rustls. A connection becomes a TLS one where it is, whether it was just
//! made or has spoken in the clear first, as database protocols do.
//!
//! Whom to trust is the system's own answer unless the script names
//! authorities, which then replace it, as in Node.

use std::sync::{Arc, Mutex, PoisonError};

use rquickjs::{Array, Ctx, Function, IntoJs as _, Object, Result, Value};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::{ParsedCertificate, WebPkiClientVerifier};
use rustls::{
  CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme,
  SupportedProtocolVersion,
};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

use super::bundled::{Bundled, bundled_module};
use crate::buffer::Buffer;
use crate::node::coded;

static TLS: Bundled = Bundled::new("ferrijs:tls", include_str!("tls.js"));

fn provider() -> Arc<CryptoProvider> {
  CryptoProvider::get_default()
    .cloned()
    .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
}

/// Why a certificate or a handshake was refused, as Node names it.
#[derive(Clone, Debug)]
pub(super) struct Problem {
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

  pub(super) fn into_js<'js>(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let error = rquickjs::Exception::from_message(ctx.clone(), &self.message)?;
    error.set("code", self.code)?;
    Ok(error.into_value())
  }
}

/// OpenSSL's names for what is wrong with a certificate, which scripts match.
fn explain(error: &rustls::Error, own_issuer: bool) -> Problem {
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
    _ if own_issuer => Problem::new("DEPTH_ZERO_SELF_SIGNED_CERT", "self-signed certificate"),
    _ => Problem::new(
      "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
      "unable to verify the first certificate",
    ),
  }
}

/// Whether a certificate names itself as its issuer. Both names stand in the
/// signed part, one validity apart.
fn is_own_issuer(certificate: &[u8]) -> bool {
  fn item(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = bytes.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
      (usize::from(first), rest)
    } else {
      let count = usize::from(first & 0x7f);
      if count > 4 || rest.len() < count {
        return None;
      }
      let (digits, rest) = rest.split_at(count);
      (
        digits.iter().fold(0, |length, digit| length << 8 | usize::from(*digit)),
        rest,
      )
    };
    (rest.len() >= length).then(|| (tag, &rest[..length], &rest[length..]))
  }
  let names = || {
    let (_, whole, _) = item(certificate)?;
    let (_, mut signed, _) = item(whole)?;
    let mut parts = Vec::new();
    while let Some((tag, content, rest)) = item(signed) {
      // The version is the one part that may be missing before the names.
      if tag != 0xa0 {
        parts.push(content);
      }
      signed = rest;
      if parts.len() == 5 {
        break;
      }
    }
    // Serial number, signature, issuer, validity, subject.
    Some(parts.get(2)? == parts.get(4)?)
  };
  names().unwrap_or(false)
}

#[derive(Debug)]
struct Verifier {
  inner: Arc<dyn ServerCertVerifier>,
  /// The authorities the script named. One may be the server's own
  /// certificate, which no chain leads up to.
  named: Vec<CertificateDer<'static>>,
  /// Whether the script checks the name itself. Only taken up with named
  /// authorities: there the chain is known to hold by the time the name is
  /// looked at, and the system's verifier promises no such order.
  any_name: bool,
  reject: bool,
  problem: Arc<Mutex<Option<Problem>>>,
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
    if wrong_name && self.any_name {
      return Ok(());
    }
    // Its dates have been looked at by the time this is what is wrong.
    let is_authority =
      matches!(reason, CertificateError::Other(other) if format!("{other:?}").contains("CaUsedAsEndEntity"));
    if is_authority && self.named.iter().any(|named| named.as_ref() == leaf.as_ref()) {
      if self.any_name {
        return Ok(());
      }
      return rustls::client::verify_server_name(&ParsedCertificate::try_from(leaf)?, name);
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
      let problem = explain(&error, is_own_issuer(leaf));
      *self.problem.lock().unwrap_or_else(PoisonError::into_inner) = Some(problem);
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
    self.inner.verify_tls12_signature(message, certificate, signature)
  }

  fn verify_tls13_signature(
    &self,
    message: &[u8],
    certificate: &CertificateDer<'_>,
    signature: &DigitallySignedStruct,
  ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    self.inner.verify_tls13_signature(message, certificate, signature)
  }

  fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
    self.inner.supported_verify_schemes()
  }
}

/// One side of a handshake, ready to be made.
pub(super) enum Setup {
  Client(Arc<ClientConfig>, ServerName<'static>, Arc<Mutex<Option<Problem>>>),
  Server(Arc<ServerConfig>),
}

/// What a handshake settled.
pub(super) struct Settled {
  problem: Option<Problem>,
  protocol: Option<&'static str>,
  cipher: Option<String>,
  alpn: Option<Vec<u8>>,
  servername: Option<String>,
  certificates: Vec<Vec<u8>>,
}

impl Settled {
  pub(super) fn into_js<'js>(self, ctx: &Ctx<'js>) -> Result<Object<'js>> {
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
    Ok(object)
  }
}

/// PEM text, bytes of it, or a list of either.
fn pem<'js>(ctx: &Ctx<'js>, options: &Object<'js>, name: &str) -> Result<Vec<Vec<u8>>> {
  let value: Value<'js> = options.get(name)?;
  let one = |value: Value<'js>| -> Result<Vec<u8>> {
    match value.as_string() {
      Some(text) => Ok(text.to_string()?.into_bytes()),
      None => super::bytes::buffer_source_bytes(ctx, &value),
    }
  };
  if value.is_undefined() || value.is_null() {
    return Ok(Vec::new());
  }
  if let Some(list) = value.as_array() {
    return list.iter::<Value<'js>>().map(|value| one(value?)).collect();
  }
  Ok(vec![one(value)?])
}

fn bad_pem(ctx: &Ctx<'_>, what: &str) -> rquickjs::Error {
  coded(
    ctx,
    "Error",
    "ERR_OSSL_PEM_NO_START_LINE",
    &format!("no usable {what} in the PEM given"),
  )
}

fn certificates<'js>(ctx: &Ctx<'js>, options: &Object<'js>, name: &str) -> Result<Vec<CertificateDer<'static>>> {
  let mut found = Vec::new();
  for text in pem(ctx, options, name)? {
    let before = found.len();
    for certificate in CertificateDer::pem_slice_iter(&text) {
      found.push(certificate.map_err(|_| bad_pem(ctx, "certificate"))?);
    }
    if found.len() == before {
      return Err(bad_pem(ctx, "certificate"));
    }
  }
  Ok(found)
}

type Identity = Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>;

fn identity<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Identity> {
  let chain = certificates(ctx, options, "cert")?;
  let Some(key) = pem(ctx, options, "key")?.into_iter().next() else {
    return Ok(None);
  };
  let key = PrivateKeyDer::from_pem_slice(&key).map_err(|_| bad_pem(ctx, "private key"))?;
  Ok((!chain.is_empty()).then_some((chain, key)))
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

impl Setup {
  pub(super) fn read<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Self> {
    let alpn: Vec<Vec<u8>> = options
      .get::<_, Option<Vec<String>>>("ALPNProtocols")?
      .unwrap_or_default()
      .into_iter()
      .map(String::into_bytes)
      .collect();
    if options.get::<_, Option<bool>>("isServer")?.unwrap_or(false) {
      return Self::server(ctx, options, alpn);
    }
    let provider = provider();
    let named = certificates(ctx, options, "ca")?;
    let inner: Arc<dyn ServerCertVerifier> = if named.is_empty() {
      Arc::new(rustls_platform_verifier::Verifier::new(Arc::clone(&provider)).map_err(|error| refused(ctx, error))?)
    } else {
      WebPkiServerVerifier::builder_with_provider(roots(&named), Arc::clone(&provider))
        .build()
        .map_err(|error| refused(ctx, error))?
    };
    let problem = Arc::default();
    let verifier = Verifier {
      inner,
      named,
      any_name: options.get::<_, Option<bool>>("anyName")?.unwrap_or(false),
      reject: options.get::<_, Option<bool>>("rejectUnauthorized")?.unwrap_or(true),
      problem: Arc::clone(&problem),
    };
    let builder = ClientConfig::builder_with_provider(provider)
      .with_protocol_versions(&versions(ctx, options)?)
      .map_err(|error| refused(ctx, error))?
      .dangerous()
      .with_custom_certificate_verifier(Arc::new(verifier));
    let mut config = match identity(ctx, options)? {
      Some((chain, key)) => builder
        .with_client_auth_cert(chain, key)
        .map_err(|error| refused(ctx, error))?,
      None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = alpn;
    // The name to ask for and to check. An address is checked and, as the
    // protocol has it, never asked for.
    let servername: Option<String> = options.get("servername")?;
    let host: String = options.get("host")?;
    let name = servername.filter(|name| !name.is_empty()).unwrap_or(host);
    let name = ServerName::try_from(name).map_err(|_| {
      coded(
        ctx,
        "TypeError",
        "ERR_INVALID_ARG_VALUE",
        "The property 'options.servername' is invalid",
      )
    })?;
    Ok(Self::Client(Arc::new(config), name, problem))
  }

  fn server<'js>(ctx: &Ctx<'js>, options: &Object<'js>, alpn: Vec<Vec<u8>>) -> Result<Self> {
    let provider = provider();
    let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
      .with_protocol_versions(&versions(ctx, options)?)
      .map_err(|error| refused(ctx, error))?;
    let builder = if options.get::<_, Option<bool>>("requestCert")?.unwrap_or(false) {
      let clients = WebPkiClientVerifier::builder_with_provider(roots(&certificates(ctx, options, "ca")?), provider);
      let clients = if options.get::<_, Option<bool>>("rejectUnauthorized")?.unwrap_or(true) {
        clients
      } else {
        clients.allow_unauthenticated()
      };
      builder.with_client_cert_verifier(clients.build().map_err(|error| refused(ctx, error))?)
    } else {
      builder.with_no_client_auth()
    };
    let Some((chain, key)) = identity(ctx, options)? else {
      return Err(refused(ctx, "a TLS server needs a `key` and a `cert`"));
    };
    let mut config = builder
      .with_single_cert(chain, key)
      .map_err(|error| refused(ctx, error))?;
    config.alpn_protocols = alpn;
    Ok(Self::Server(Arc::new(config)))
  }

  pub(super) async fn shake(self, stream: TcpStream) -> std::result::Result<(TlsStream<TcpStream>, Settled), Problem> {
    let failed = |error: &std::io::Error| match error.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
      Some(error) => explain(error, false),
      None => Problem::new(
        "ECONNRESET",
        "Client network socket disconnected before secure TLS connection was established",
      ),
    };
    let (stream, problem) = match self {
      Self::Client(config, name, problem) => {
        let made = TlsConnector::from(config).connect(name, stream).await;
        let problem = problem.lock().unwrap_or_else(PoisonError::into_inner).take();
        match made {
          Ok(stream) => (TlsStream::Client(stream), problem),
          Err(error) => return Err(problem.unwrap_or_else(|| failed(&error))),
        }
      },
      Self::Server(config) => match TlsAcceptor::from(config).accept(stream).await {
        Ok(stream) => (TlsStream::Server(stream), None),
        Err(error) => return Err(failed(&error)),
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
    };
    Ok((stream, settled))
  }
}

fn roots(named: &[CertificateDer<'static>]) -> Arc<RootCertStore> {
  let mut roots = RootCertStore::empty();
  roots.add_parsable_certificates(named.iter().cloned());
  Arc::new(roots)
}

fn build<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let deps = Object::new(ctx.clone())?;
  deps.set("net", super::net::namespace(ctx)?)?;
  deps.set("inner", super::net::inner(ctx)?)?;
  deps.set("Buffer", ctx.globals().get::<_, Value<'js>>("Buffer")?)?;
  let load: Function<'js> = TLS.evaluate(ctx)?.get()?;
  load.call((deps,))
}

bundled_module!(
  /// `import tls from 'node:tls'`.
  TlsModule,
  build,
  [
    "DEFAULT_CIPHERS",
    "DEFAULT_ECDH_CURVE",
    "DEFAULT_MAX_VERSION",
    "DEFAULT_MIN_VERSION",
    "SecureContext",
    "Server",
    "TLSSocket",
    "checkServerIdentity",
    "connect",
    "createSecureContext",
    "createServer",
    "getCiphers",
    "rootCertificates"
  ]
);
