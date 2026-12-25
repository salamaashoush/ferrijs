#![allow(clippy::expect_used)]
//! `node:crypto` beyond its keys: hashes and signatures as streams, and the
//! functions that make and compare bytes.

use ferrijs::{RunOptions, Runtime};
use serde_json::json;

async fn run(source: &str) -> serde_json::Value {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack))
}

#[tokio::test]
async fn a_hash_is_a_stream_whether_or_not_there_were_any() {
  let value = run(
    r"const crypto = require('crypto');
      const hash = crypto.createHash('md5');
      const names = []; for (const name in crypto.createHash('md5')) names.push(name);
      const early = [names.includes('update'), typeof hash.pipe, 'on' in hash, hash instanceof crypto.Hash];
      hash.write('a'); hash.end('bc');
      const read = hash.read().toString('hex');
      const { Transform, Writable, Readable } = require('stream');
      const { pipeline } = require('stream/promises');
      const kinds = [hash instanceof Transform, crypto.createHmac('md5', 'k') instanceof Transform,
        crypto.createSign('sha256') instanceof Writable, crypto.createSign('sha256') instanceof Transform];
      let piped; await pipeline(Readable.from(['a', 'bc']), crypto.createHash('md5').setEncoding('hex'),
        async (parts) => { for await (const part of parts) piped = part });
      return [early, read, kinds, piped]",
  )
  .await;
  let abc = "900150983cd24fb0d6963f7d28e17f72";
  assert_eq!(
    value,
    json!([[true, "function", true, true], abc, [true, true, true, false], abc])
  );
}

#[tokio::test]
async fn what_was_piped_into_a_signature_is_what_it_signs() {
  let value = run(
    r"const crypto = require('crypto'); const { finished } = require('stream/promises');
      const { publicKey, privateKey } = await require('util').promisify(crypto.generateKeyPair)('ec', { namedCurve: 'P-256' });
      const sign = crypto.createSign('sha256'); sign.write('one'); sign.end('two'); await finished(sign);
      const signature = sign.sign(privateKey, 'hex');
      const again = (() => { try { return sign.sign(privateKey) } catch (error) { return error.code } })();
      return [crypto.createVerify('sha256').update('onetwo').verify(publicKey, signature, 'hex'),
        crypto.createVerify('sha256').update('other').verify(publicKey, signature, 'hex'), again]",
  )
  .await;
  assert_eq!(value, json!([true, false, "ERR_CRYPTO_INVALID_STATE"]));
}

#[tokio::test]
async fn hashes_are_copied_extended_and_made_at_once() {
  let value = run(
    r"const crypto = require('crypto');
      class Own extends crypto.Hash { constructor() { super('md5') } hex() { return this.digest('hex') } }
      const first = crypto.createHash('md5').update('ab'); const copy = first.copy(); first.update('x');
      const threw = (call) => { try { return call() } catch (error) { return error.code ?? error.message } };
      return [new Own().update('abc').hex(), copy.update('c').digest('hex'), crypto.hash('md5', 'abc'),
        crypto.createHash('shake128', { outputLength: 2 }).update('').digest('hex'),
        threw(() => crypto.createHash('shake128')), threw(() => crypto.createHash('nope')), threw(() => copy.digest())]",
  )
  .await;
  let abc = "900150983cd24fb0d6963f7d28e17f72";
  assert_eq!(
    value,
    json!([
      abc,
      abc,
      abc,
      "7f9c",
      "ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH",
      "Digest method not supported",
      "ERR_CRYPTO_HASH_FINALIZED"
    ])
  );
}

#[tokio::test]
async fn a_key_is_refused_rather_than_made_otherwise_than_asked() {
  let value = run(
    r"const crypto = require('crypto');
      const threw = (kind, options) => { try { crypto.generateKeyPairSync(kind, options); return 'made' } catch (error) { return error.code } };
      return [threw('ec', { namedCurve: 'P-256', paramEncoding: 'explicit' }), threw('ec', { namedCurve: 'P-256', paramEncoding: 'named' }),
        threw('ec', { namedCurve: 'nope' }), threw('rsa', { modulusLength: 2048, publicExponent: 4 }), threw('x448'),
        ...[[1024, 3], [2048, 17], [2048, undefined]].map(([modulusLength, publicExponent]) => {
          const { privateKey } = crypto.generateKeyPairSync('rsa', { modulusLength, publicExponent });
          const made = privateKey.asymmetricKeyDetails;
          return [made.modulusLength, String(made.publicExponent)] })]",
  )
  .await;
  let unavailable = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
  assert_eq!(
    value,
    json!([
      unavailable,
      "made",
      "ERR_CRYPTO_INVALID_CURVE",
      unavailable,
      unavailable,
      [1024, "3"],
      [2048, "17"],
      [2048, "65537"]
    ])
  );
}

#[tokio::test]
async fn callbacks_get_random_bytes_numbers_and_secrets() {
  let value = run(
    r"const crypto = require('crypto');
      const later = (name, ...args) => new Promise((resolve) => crypto[name](...args, (error, value) => resolve([error ?? null, value])));
      const view = new Uint16Array(4);
      const [bytes, many, filled, number, secret] = await Promise.all([later('randomBytes', 5), later('randomBytes', 100000),
        later('randomFill', view, 1, 2), later('randomInt', 3), later('generateKey', 'aes', { length: 256 })]);
      return [bytes[0], bytes[1].length, many[1].length, many[1].some((byte) => byte > 0), filled[1] === view, view[0], view[3],
        number[1] < 3, secret[1].symmetricKeySize, typeof globalThis.crypto.createHash]",
  )
  .await;
  assert_eq!(
    value,
    json!([null, 5, 100_000, true, true, 0, 0, true, 32, "undefined"])
  );
}

/// Ciphers, key derivation, RSA encryption, Diffie-Hellman and primes: each line
/// says what came of a call, or what it threw. Recorded in Node 27 with:
///
/// ```sh
/// node --input-type=module -e "import r from './crypto_ciphers.mjs'; console.log(JSON.stringify(r))" > crypto_ciphers.node.json
/// ```
#[tokio::test]
async fn ciphers_and_agreements_come_out_as_in_node() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let source = include_str!("fixtures/crypto_ciphers.mjs");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  let ours = run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack));
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/crypto_ciphers.node.json")).expect("json");
  let (ours, node) = (ours.as_array().expect("lines"), node.as_array().expect("lines"));
  assert_eq!(ours.len(), node.len());
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
}

/// Signatures and messages that Node 27 made with RSA keys of its own, in the ways
/// that AWS-LC's interface has nothing for: short keys, small exponents, PSS with
/// any salt, digests old and new, and a mask with another digest than the label.
#[tokio::test]
async fn what_node_signed_and_encrypted_is_read_here() {
  let made = include_str!("fixtures/crypto_rsa.node.json");
  let source = format!(
    r"const crypto = require('crypto'); const message = Buffer.from('message'); let count = 0;
      const given = (options) => Object.fromEntries(Object.entries(options).filter(([, value]) => value !== null));
      for (const key of {made}) {{
        const [own, theirs] = [
          crypto.createPrivateKey({{ key: Buffer.from(key.private, 'hex'), format: 'der', type: 'pkcs8' }}),
          crypto.createPublicKey({{ key: Buffer.from(key.public, 'hex'), format: 'der', type: 'spki' }}),
        ];
        for (const [digest, options, signature] of key.signatures) {{
          for (const how of [given(options), {{ ...given(options), saltLength: undefined }}]) {{
            const check = (data) => crypto.verify(digest, data, {{ key: theirs, ...how }}, Buffer.from(signature, 'hex'));
            if (!check(message) || check('other')) throw new Error(`${{key.name}} ${{digest}} ${{JSON.stringify(how)}}`);
          }}
          const signed = crypto.sign(digest, message, {{ key: own, ...given(options) }});
          if (!crypto.verify(digest, message, {{ key: theirs, ...given(options) }}, signed)) throw new Error(`own ${{key.name}} ${{digest}}`);
          count++;
        }}
        for (const [options, sent] of key.messages) {{
          const how = given(options);
          const read = crypto.privateDecrypt({{ key: own, ...how }}, Buffer.from(sent, 'hex'));
          const again = crypto.privateDecrypt({{ key: own, ...how }}, crypto.publicEncrypt({{ key: theirs, ...how }}, message));
          if (!read.equals(message) || !again.equals(message)) throw new Error(`${{key.name}} ${{JSON.stringify(how)}}`);
          count++;
        }}
      }}
      return count"
  );
  assert_eq!(run(&source).await, json!(76));
}
