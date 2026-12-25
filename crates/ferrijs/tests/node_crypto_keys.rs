#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `KeyObject`, signing and the rest of `node:crypto`'s key API, held to
//! Node: each scenario logs what it sees and the log must be what Node 27
//! logged for the same module. The keys are fixed JWKs and a certificate
//! made for one of them, so every encoding and every deterministic
//! signature is compared byte for byte; the ECDSA and RSA-PSS signatures
//! Node made are embedded and verified here.
//!
//! Recorded with:
//!
//! ```sh
//! node --input-type=module -e "import r from './crypto_keys.mjs'; console.log(JSON.stringify(r))" > crypto_keys.node.json
//! ```

use ferrijs::{RunOptions, Runtime};

async fn module(source: &str) -> serde_json::Value {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  run.result.unwrap_or_else(|e| panic!("{e}\n{:?}", e.stack))
}

#[tokio::test]
async fn every_scenario_logs_what_node_logs() {
  let ours = module(include_str!("fixtures/crypto_keys.mjs")).await;
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/crypto_keys.node.json")).unwrap();
  let (ours, node) = (ours.as_array().unwrap(), node.as_array().unwrap());
  assert_eq!(ours.len(), node.len());
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
}

#[tokio::test]
async fn import_and_require_share_one_instance() {
  let out = module(
    "import crypto, { KeyObject, createHash } from 'node:crypto';
     import * as bare from 'crypto';
     const required = require('crypto');
     const key = required.createSecretKey(Buffer.from('k'));
     export default [
       required === crypto,
       bare.default === crypto,
       key instanceof KeyObject,
       required.createHash === createHash,
       crypto.webcrypto === globalThis.crypto,
       typeof crypto.randomUUID(),
     ];",
  )
  .await;
  assert_eq!(out, serde_json::json!([true, true, true, true, true, "string"]));
}

/// A signature is the one that was asked for, or there is none: what checks it asks
/// for the very same salt and digest, and takes no other.
#[tokio::test]
async fn a_signature_is_the_one_asked_for() {
  let out = module(
    "import crypto from 'node:crypto';
     const rsa = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
     const p384 = crypto.generateKeyPairSync('ec', { namedCurve: 'P-384' });
     const code = (fn) => { try { return fn(); } catch (e) { return e.code; } };
     const data = Buffer.from('m');
     const longest = 256 - 32 - 2;
     const signed = ({ privateKey, publicKey }, digest, options, exact, other) => {
       const signature = crypto.sign(digest, data, { key: privateKey, ...options });
       const check = (digest, options) => crypto.verify(digest, data, { key: publicKey, ...options }, signature);
       return [check(digest, { ...options, ...exact }), check(other.digest ?? digest, { ...options, ...other })];
     };
     const label = 'ENCRYPTED PRIVATE KEY';
     const encrypted = `-----BEGIN ${label}-----\\nMAA=\\n-----END ${label}-----\\n`;
     export default [
       signed(rsa, 'sha256', { padding: 6 }, { saltLength: longest }, { saltLength: 32 }),
       signed(rsa, 'sha256', { padding: 6, saltLength: 20 }, {}, { saltLength: 32 }),
       signed(rsa, 'sha256', { padding: 6, saltLength: 32 }, {}, { saltLength: 20 }),
       signed(rsa, 'sha1', {}, {}, { digest: 'sha256' }),
       signed(p384, 'sha256', {}, {}, { digest: 'sha384' }),
       signed(rsa, 'sha224', {}, {}, { padding: 6 }),
       code(() => crypto.sign('sha256', data, { key: rsa.privateKey, padding: 6, saltLength: longest + 1 })),
       code(() => crypto.createPrivateKey({ key: encrypted, passphrase: 'x' })),
       code(() => crypto.generateKeyPairSync('rsa', { modulusLength: 256 })),
     ];",
  )
  .await;
  let alone = [true, false];
  assert_eq!(
    out,
    serde_json::json!([
      alone,
      alone,
      alone,
      alone,
      alone,
      alone,
      "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE",
      "ERR_OSSL_UNSUPPORTED",
      "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
    ])
  );
}

/// Private keys that Node 27 wrote under a passphrase, and what is written here and
/// read back. The fixture has the lines between the PEM labels, and what they hold.
#[tokio::test]
async fn a_key_under_a_passphrase_opens_with_that_and_nothing_else() {
  let source = format!(
    r"import crypto from 'node:crypto';
      const code = (fn) => {{ try {{ return fn() }} catch (error) {{ return error.code }} }};
      const seen = [];
      for (const {{ type, label, cipher, passphrase, locked, key }} of {}) {{
        const name = `${{label}} PRIVATE KEY`;
        const headers = locked.filter((line) => line.includes(':')).concat('').slice(0, locked[0].includes(':') ? undefined : 0);
        const body = locked.filter((line) => !line.includes(':'));
        const pem = [`-----BEGIN ${{name}}-----`, ...headers, ...body, `-----END ${{name}}-----`, ''].join('\n');
        const read = (pem, passphrase) => code(() => crypto.createPrivateKey({{ key: pem, passphrase }})
          .export({{ type: 'pkcs8', format: 'der' }}).toString('hex') === key);
        const own = crypto.createPrivateKey({{ key: pem, passphrase }}).export({{ type, format: 'pem', cipher, passphrase }});
        seen.push([read(pem, passphrase), read(own, passphrase), own.split('\n')[0] === pem.split('\n')[0],
          read(pem), read(pem, 'another')]);
      }}
      export default seen;",
    include_str!("fixtures/crypto_locked.node.json"),
  );
  let expected = serde_json::json!([true, true, true, "ERR_MISSING_PASSPHRASE", "ERR_OSSL_BAD_DECRYPT"]);
  let out = module(&source).await;
  for seen in out.as_array().unwrap() {
    assert_eq!(*seen, expected);
  }
  assert_eq!(out.as_array().unwrap().len(), 5);
}
