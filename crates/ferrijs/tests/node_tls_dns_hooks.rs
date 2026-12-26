#![cfg(feature = "tls")]
#![allow(clippy::expect_used, clippy::panic)]
//! `node:tls`, `node:https`, `node:dns` and `node:async_hooks`, each against
//! something made here. The expected answers are Node 27's.

use std::time::Duration;

use ferrijs::{Permissions, RunOptions, Runtime};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use serde_json::{Value, json};

async fn eval(permissions: Permissions, source: &str, args: &[Value]) -> Value {
  let rt = Runtime::builder()
    .permissions(permissions)
    .build()
    .await
    .expect("realm");
  let options = RunOptions {
    timeout: Some(Duration::from_secs(20)),
    ..RunOptions::default().until_idle()
  };
  let run = rt.eval_script(source, args, options).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

fn loopback() -> Permissions {
  Permissions::none().allow_net(["127.0.0.1"]).expect("rule")
}

/// An authority, and what it signed: a certificate that holds and one that
/// ran out.
fn certificates() -> Value {
  let mut authority = CertificateParams::new(Vec::new()).expect("params");
  // Not the name rcgen gives everything, or what it signs looks self-signed.
  authority
    .distinguished_name
    .push(rcgen::DnType::CommonName, "Test authority");
  authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
  let authority = CertifiedIssuer::self_signed(authority, KeyPair::generate().expect("key")).expect("authority");
  let signed = |until: i32| {
    let key = KeyPair::generate().expect("key");
    let mut params = CertificateParams::new(["good.test".to_owned(), "127.0.0.1".to_owned()]).expect("params");
    params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    params.not_after = rcgen::date_time_ymd(until, 1, 1);
    let certificate = params.signed_by(&key, &authority).expect("signed");
    json!({ "cert": certificate.pem(), "key": key.serialize_pem() })
  };
  // Its name is in the subject alone, as it was done before there were others.
  let named = |name: &str| {
    let key = KeyPair::generate().expect("key");
    let mut params = CertificateParams::new(Vec::new()).expect("params");
    params.distinguished_name.push(rcgen::DnType::CommonName, name);
    let certificate = params.signed_by(&key, &authority).expect("signed");
    json!({ "cert": certificate.pem(), "key": key.serialize_pem() })
  };
  json!({ "ca": authority.pem(), "good": signed(2090), "old": signed(2021), "named": named("plain.test") })
}

const TLS: &str = "const [{ ca, good, old, named }] = args; const tls = require('tls'); const https = require('https'); const net = require('net'); const { once } = require('events');
  const serve = async (options, heard) => { const server = tls.createServer(options, heard).listen(0, '127.0.0.1'); await once(server, 'listening'); return server };
  const text = async (stream) => { let all = ''; for await (const part of stream) all += part; return all };
  const dial = (server, options) => new Promise((resolve) => { const socket = tls.connect({ port: server.address().port, host: '127.0.0.1', ...options });
    socket.on('error', (e) => resolve(e.code)); socket.on('secureConnect', async () => resolve([socket.authorized, socket.authorizationError, await text(socket)])) }); ";

#[tokio::test]
async fn a_certificate_is_believed_only_when_it_holds() {
  let source = format!(
    "{TLS} const server = await serve(good, (socket) => socket.end('in')); const late = await serve(old, (socket) => socket.end('in'));
     const answers = [await dial(server, {{ ca }}), await dial(server, {{ ca, servername: 'good.test' }}), await dial(server, {{ ca, servername: 'other.test' }}),
       await dial(server, {{}}), await dial(server, {{ rejectUnauthorized: false }}), await dial(late, {{ ca }}),
       await dial(server, {{ ca, checkServerIdentity: () => Object.assign(new Error('no'), {{ code: 'MINE' }}) }})];
     server.close(); late.close(); return answers"
  );
  let out = eval(loopback(), &source, &[certificates()]).await;
  let unknown = "UNABLE_TO_VERIFY_LEAF_SIGNATURE";
  assert_eq!(
    out,
    json!([
      [true, null, "in"],
      [true, null, "in"],
      "ERR_TLS_CERT_ALTNAME_INVALID",
      unknown,
      [false, unknown, "in"],
      "CERT_HAS_EXPIRED",
      "MINE"
    ])
  );
}

/// Nothing here speaks HTTP/2, which a server would choose of the two.
#[tokio::test]
async fn http2_is_not_offered_beside_what_can_be_spoken() {
  let source = format!(
    "{TLS} const server = await serve({{ ...good, ALPNProtocols: ['h2', 'http/1.1'] }}, (socket) => socket.end(String(socket.alpnProtocol)));
     const said = async (ALPNProtocols) => (await dial(server, {{ ca, ALPNProtocols }}))[2];
     const answers = [await said(['h2', 'http/1.1']), await said(['http/1.1', 'h2']), await said(['h2']), await said([])]; server.close(); return answers"
  );
  assert_eq!(
    eval(loopback(), &source, &[certificates()]).await,
    json!(["http/1.1", "http/1.1", "h2", "false"])
  );
}

#[tokio::test]
async fn a_plain_connection_goes_on_in_tls() {
  let source = format!(
    "{TLS} const server = net.createServer((socket) => socket.once('data', () => {{ socket.write('ready');
       const secure = new tls.TLSSocket(socket, {{ isServer: true, ...good }}); secure.on('data', (part) => secure.end('secret ' + part)) }})).listen(0, '127.0.0.1');
     await once(server, 'listening'); const socket = net.connect(server.address().port, '127.0.0.1'); socket.write('STARTTLS'); await once(socket, 'data');
     const secure = tls.connect({{ socket, ca, servername: 'good.test' }}); secure.write('word'); const said = await text(secure); server.close(); return said"
  );
  assert_eq!(eval(loopback(), &source, &[certificates()]).await, json!("secret word"));
}

#[tokio::test]
async fn a_session_is_taken_up_again_only_where_it_was_believed() {
  let source = format!(
    "{TLS} const server = await serve(good, (socket) => socket.end('in'));
     const twice = async (options) => {{ const seen = []; for (let i = 0; i < 2; i++) {{
       const socket = tls.connect({{ port: server.address().port, host: '127.0.0.1', ...options }}); await once(socket, 'secureConnect');
       seen.push(socket.isSessionReused(), socket.authorized); await text(socket) }} return seen }};
     const answers = [await twice({{ ca }}), await twice({{ rejectUnauthorized: false }})]; server.close(); return answers"
  );
  assert_eq!(
    eval(loopback(), &source, &[certificates()]).await,
    json!([[false, true, true, true], [false, false, false, false]])
  );
}

#[tokio::test]
async fn a_server_shows_the_certificate_of_the_name_that_was_asked_for() {
  let source = format!(
    "{TLS} const server = await serve(good, (socket) => socket.end(String(socket.servername))); server.addContext('*.plain.test', named);
     server.addContext('plain.test', tls.createSecureContext(named));
     const chosen = await serve({{ SNICallback: (name, done) => name === 'plain.test' ? done(null, tls.createSecureContext(named)) : done(new Error('none')) }}, (socket) => socket.end('in'));
     const refused = once(chosen, 'tlsClientError');
     const answers = [await dial(server, {{ ca, servername: 'plain.test' }}), await dial(server, {{ ca, servername: 'good.test' }}),
       await dial(server, {{ ca, servername: 'a.plain.test' }}), await dial(chosen, {{ ca, servername: 'plain.test' }})];
     await dial(chosen, {{ ca, servername: 'other.test' }}); answers.push((await refused)[0].message);
     server.close(); chosen.close(); return answers"
  );
  assert_eq!(
    eval(loopback(), &source, &[certificates()]).await,
    json!([
      [true, null, "plain.test"],
      [true, null, "good.test"],
      "ERR_TLS_CERT_ALTNAME_INVALID",
      [true, null, "in"],
      "none"
    ])
  );
}

#[tokio::test]
async fn tls_goes_over_any_stream() {
  let source = format!(
    "{TLS} const {{ duplexPair }} = require('stream'); const [near, far] = duplexPair();
     const server = tls.createServer(good, (socket) => socket.pipe(socket)); server.emit('connection', far);
     const secure = tls.connect({{ socket: near, ca, servername: 'good.test' }}); secure.end('through a pair');
     const said = await text(secure); const failed = new tls.TLSSocket(duplexPair()[0]);
     failed.destroy(new Error('gone')); const [error] = await once(failed, 'error');
     return [said, secure.authorized, secure.getProtocol(), error.message]"
  );
  assert_eq!(
    eval(loopback(), &source, &[certificates()]).await,
    json!(["through a pair", true, "TLSv1.3", "gone"])
  );
}

#[tokio::test]
async fn only_the_named_ciphers_are_spoken_and_a_key_fits_its_certificate() {
  let source = format!(
    "{TLS} const server = await serve({{ ...good, maxVersion: 'TLSv1.2', ciphers: 'ECDHE-ECDSA-AES128-GCM-SHA256' }}, (socket) => socket.end(socket.getCipher().name));
     const threw = (call) => {{ try {{ call(); return 'made' }} catch (error) {{ return error.code }} }};
     const answers = [await dial(server, {{ ca }}), await dial(server, {{ ca, ciphers: 'ECDHE-ECDSA-AES256-GCM-SHA384', maxVersion: 'TLSv1.2' }}) !== null,
       threw(() => tls.createSecureContext({{ ciphers: 'RC4-MD5' }})), threw(() => tls.createSecureContext({{ cert: good.cert, key: old.key }}))];
     server.close(); return answers"
  );
  assert_eq!(
    eval(loopback(), &source, &[certificates()]).await,
    json!([
      [true, null, "ECDHE-ECDSA-AES128-GCM-SHA256"],
      true,
      "ERR_SSL_NO_CIPHER_MATCH",
      "ERR_OSSL_X509_KEY_VALUES_MISMATCH"
    ])
  );
}

// One connection counts: the last is refused before the server is done with it.
#[tokio::test]
async fn an_https_agent_does_not_share_what_trusts_differently() {
  let source = format!(
    "{TLS} const server = https.createServer(good, (request, response) => response.end(request.url)).listen(0, '127.0.0.1'); await once(server, 'listening');
     let made = 0; server.on('secureConnection', () => made++); const agent = new https.Agent({{ keepAlive: true }});
     const get = (options) => new Promise((resolve) => https.get({{ port: server.address().port, host: '127.0.0.1', path: '/a', agent, ...options }},
       async (answer) => resolve([answer.statusCode, await text(answer)])).on('error', (e) => resolve(e.code)));
     const answers = [await get({{ ca }}), await get({{ ca }}), await get({{}})]; agent.destroy(); server.closeAllConnections(); server.close(); return [answers, made]"
  );
  assert_eq!(
    eval(loopback(), &source, &[certificates()]).await,
    json!([[[200, "/a"], [200, "/a"], "UNABLE_TO_VERIFY_LEAF_SIGNATURE"], 1])
  );
}

/// A name server that knows one name, and answers a stranger's id first.
async fn name_server() -> std::net::SocketAddr {
  let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind");
  let address = socket.local_addr().expect("address");
  tokio::spawn(async move {
    let mut question = [0; 512];
    while let Ok((count, from)) = socket.recv_from(&mut question).await {
      let asked = &question[..count];
      let mut answer = asked.to_vec();
      let known = asked[12..].starts_with(b"\x05known\x04test\0");
      answer[2] = 0x81;
      answer[3] = if known { 0x80 } else { 0x83 };
      let record: &[u8] = match asked[count - 3] {
        // `MX 10 mail.known.test`, its name continued in the question.
        15 => b"\xc0\x0c\0\x0f\0\x01\0\0\0\x3c\0\x09\0\x0a\x04mail\xc0\x0c",
        33 => b"\xc0\x0c\0\x21\0\x01\0\0\0\x3c\0\x0a\0\x01\0\x02\x04\xd2\x01a\xc0\x0c",
        16 => b"\xc0\x0c\0\x10\0\x01\0\0\0\x3c\0\x05\x02ab\x01c",
        _ => b"",
      };
      if known && !record.is_empty() {
        answer[7] = 1;
        answer.extend_from_slice(record);
      }
      let mut stranger = answer.clone();
      stranger[0] ^= 0xff;
      let _ = socket.send_to(&stranger, from).await;
      let _ = socket.send_to(&answer, from).await;
    }
  });
  address
}

#[tokio::test]
async fn records_are_asked_of_a_name_server() {
  let server = name_server().await;
  let permissions = Permissions::none()
    .allow_net(["127.0.0.1", "known.test", "unknown.test"])
    .expect("rule");
  let source = "const { Resolver } = require('dns').promises; const resolver = new Resolver({ timeout: 2000, tries: 1 }); resolver.setServers([args[0]]);
    const code = (asked) => asked.then(() => 'answered', (e) => [e.code, e.syscall, e.hostname]);
    return [await resolver.resolveMx('known.test'), await resolver.resolveSrv('known.test'), await resolver.resolveTxt('known.test'),
      await code(resolver.resolve4('known.test')), await code(resolver.resolveMx('unknown.test')), (await code(resolver.resolveMx('secret.elsewhere.test')))[0]]";
  let out = eval(permissions, source, &[json!(server.to_string())]).await;
  assert_eq!(
    out,
    json!([
      [{ "exchange": "mail.known.test", "priority": 10, "type": "MX" }],
      [{ "priority": 1, "weight": 2, "port": 1234, "name": "a.known.test", "type": "SRV" }],
      [["ab", "c"]],
      ["ENODATA", "queryA", "known.test"],
      ["ENOTFOUND", "queryMx", "unknown.test"],
      "ERR_ACCESS_DENIED"
    ])
  );
}

#[tokio::test]
async fn a_store_follows_callbacks_and_never_leaks() {
  let source = "const { AsyncLocalStorage, AsyncResource } = require('async_hooks'); const store = new AsyncLocalStorage(); const wait = (run) => new Promise(run);
    const timer = await wait((done) => store.run('timer', () => setTimeout(() => queueMicrotask(() => process.nextTick(() => done(store.getStore()))), 1)));
    const then = await store.run('then', () => Promise.resolve().then(() => store.getStore()));
    const each = await Promise.all([1, 2, 3].map((n) => store.run(n, () => wait((done) => setTimeout(() => done(store.getStore()), 4 - n)))));
    const resource = store.run('resource', () => new AsyncResource('T')); const inside = resource.runInAsyncScope(() => store.getStore());
    const nested = store.run(1, () => [store.run(2, () => store.getStore()), store.getStore()]);
    const awaited = await store.run('kept', async () => { await null; return store.getStore() ?? 'nothing' });
    return [timer, then, each, inside, nested, awaited, store.getStore() ?? 'nothing']";
  assert_eq!(
    eval(Permissions::none(), source, &[]).await,
    json!(["timer", "then", [1, 2, 3], "resource", [2, 1], "kept", "nothing"])
  );
}

#[tokio::test]
async fn a_resolver_refuses_what_nodes_does() {
  let realm = ferrijs::Runtime::builder()
    .permissions(ferrijs::Permissions::all())
    .build()
    .await
    .expect("realm");
  let source = r"const dns = require('dns'); const said = []; const noop = () => {};
    const thrown = (run) => { try { run(); return 'fine' } catch (e) { return [e.code, e.message] } };
    const r = new dns.Resolver(); r.setServers(['[::1]:55', '1.1.1.1:0', '::2']);
    said.push(r.getServers(), thrown(() => r.setServers(['x'])), thrown(() => dns.lookup('', noop)), thrown(() => dns.resolve('a', 'HI', noop)),
      thrown(() => dns.promises.resolveNs([])), thrown(() => dns.resolve4('a\0b', noop)), thrown(() => dns.reverse('bad', noop)), thrown(() => r.setLocalAddress('::1', '::1')));
    said.push(await dns.promises.reverse('bad').catch((e) => e.code), await dns.promises.lookup('127.0.0.1'), await dns.promises.lookup('::1', { all: true }));
    said.push(await require('util').promisify(dns.lookup)('127.0.0.1')); return said";
  let run = realm.eval_script(source, &[], ferrijs::RunOptions::default()).await;
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!([
      ["[::1]:55", "1.1.1.1", "::2"],
      ["ERR_INVALID_IP_ADDRESS", "Invalid IP address: x"],
      ["ERR_INVALID_ARG_VALUE", "The argument 'hostname' must be a non-empty string. Received ''"],
      ["ERR_INVALID_ARG_VALUE", "The argument 'rrtype' is invalid. Received 'HI'"],
      ["ERR_INVALID_ARG_TYPE", "The \"name\" argument must be of type string. Received an instance of Array"],
      [
        "ERR_INVALID_ARG_VALUE",
        "The argument 'name' must be a string without null bytes. Received 'a\\x00b'"
      ],
      ["EINVAL", "getHostByAddr EINVAL bad"],
      ["ERR_INVALID_ARG_VALUE", "Cannot specify two IPv6 addresses."],
      "EINVAL",
      { "address": "127.0.0.1", "family": 4 },
      [{ "address": "::1", "family": 6 }],
      { "address": "127.0.0.1", "family": 4 }
    ])
  );
}

/// A certificate for `localhost` by way of an issuer in the middle.
fn chain() -> Value {
  let named = |name: &str, is_ca: bool| {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).expect("params");
    params.distinguished_name.push(rcgen::DnType::CommonName, name);
    if is_ca {
      params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    }
    (params, KeyPair::generate().expect("key"))
  };
  let (root, key) = named("Root", true);
  let root = CertifiedIssuer::self_signed(root, key).expect("root");
  let (middle, key) = named("Middle", true);
  let middle = CertifiedIssuer::signed_by(middle, key, &root).expect("middle");
  let (leaf, key) = named("Leaf", false);
  let leaf = leaf.signed_by(&key, &middle).expect("leaf");
  let mut mail = named("Mail", false);
  mail.0.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::EmailProtection];
  let mail = (mail.0.signed_by(&mail.1, &middle).expect("mail"), mail.1);
  json!({
    "root": root.pem(), "middle": middle.pem(),
    "leaf": leaf.pem(), "key": key.serialize_pem(),
    "mail": mail.0.pem(), "mailKey": mail.1.serialize_pem(),
  })
}

#[tokio::test]
async fn what_is_wrong_with_a_chain_has_the_code_that_node_gives_it() {
  let out = eval(
    loopback(),
    "const tls = require('tls'); const { root, middle, leaf, key, mail, mailKey } = args[0];
     const other = args[1].ca;
     const shown = (key, ...cert) => new Promise((resolve) => {
       const server = tls.createServer({ key, cert: cert.join('') }, (socket) => socket.end());
       server.listen(0, '127.0.0.1', () => {
         const socket = tls.connect({ port: server.address().port, host: '127.0.0.1', servername: 'localhost', ca: [other, ...shown.ca], rejectUnauthorized: false }, () => {
           const wrong = socket.authorizationError;
           socket.destroy(); server.close(() => resolve(wrong ? wrong.code ?? wrong : 'fine'));
         });
       });
     });
     shown.ca = [];
     const out = [await shown(key, leaf), await shown(key, leaf, middle), await shown(key, leaf, middle, root), await shown(key, leaf, root)];
     shown.ca = [root];
     return [...out, await shown(key, leaf, middle), await shown(key, leaf), await shown(mailKey, mail, middle)];",
    &[chain(), certificates()],
  )
  .await;
  assert_eq!(
    out,
    json!([
      "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
      "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
      "SELF_SIGNED_CERT_IN_CHAIN",
      "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
      "fine",
      "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
      "INVALID_PURPOSE",
    ])
  );
}

#[tokio::test]
async fn a_connection_is_kept_under_the_name_its_agent_gives_it() {
  let out = eval(
    Permissions::none().allow_net(["localhost"]).expect("rule"),
    "const https = require('https'); const { Duplex } = require('stream');
     const name = (options) => {
       const agent = new https.Agent();
       agent.createConnection = () => new Duplex({ read() {}, write(chunk, encoding, done) { done() } });
       https.get({ port: 7, agent, ...options }).on('error', () => {}).destroy();
       return Object.keys(agent.sockets)[0].replace(/:+$/, '');
     };
     return [name({}), name({ host: 'localhost' }), name({ headers: { host: 'c.example' } })];",
    &[],
  )
  .await;
  assert_eq!(
    out,
    json!(["localhost:7", "localhost:7", "localhost:7::::::::s9:c.example"])
  );
}
