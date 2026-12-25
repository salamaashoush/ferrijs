#![allow(clippy::expect_used)]
//! The Web Crypto API, held to Node: each step logs what it came to, or how it
//! was refused, and the log must be what Node 27 logged for the same module.
//! What is encrypted or digested goes in as one digest for each algorithm, over
//! every size of key, tag, IV and message.
//!
//! Recorded with:
//!
//! ```sh
//! node --input-type=module -e "import r from './web_crypto.mjs'; console.log(JSON.stringify(r))" > web_crypto.node.json
//! ```

use ferrijs::{RunOptions, Runtime};

#[tokio::test]
async fn every_step_ends_as_it_does_in_node() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let source = include_str!("fixtures/web_crypto.mjs");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  let ours: serde_json::Value = run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack));
  let node: serde_json::Value = serde_json::from_str(include_str!("fixtures/web_crypto.node.json")).expect("json");
  let (ours, node) = (ours.as_array().expect("log"), node.as_array().expect("log"));
  assert_eq!(ours.len(), node.len());
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
}

#[tokio::test]
async fn a_key_object_and_a_crypto_key_are_the_same_key() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let source = r"const { KeyObject, createPublicKey, createPrivateKey, generateKeyPairSync } = require('crypto');
    const made = [];
    for (const [kind, algorithm, uses] of [['ed25519', 'Ed25519', ['sign']], ['x25519', 'X25519', ['deriveBits']], ['ml-dsa-44', 'ML-DSA-44', ['sign']],
      ['ml-kem-768', 'ML-KEM-768', ['decapsulateBits']], ['ec', { name: 'ECDSA', namedCurve: 'P-256' }, ['sign']]]) {
      const { publicKey, privateKey } = generateKeyPairSync(kind, { namedCurve: 'P-256' });
      const key = privateKey.toCryptoKey(algorithm, true, uses);
      const pem = privateKey.export({ type: 'pkcs8', format: 'pem' });
      const raw = kind.startsWith('ml') ? 'raw-seed' : 'raw-private';
      const bytes = privateKey.export({ format: raw });
      made.push([key.type, KeyObject.from(key).equals(privateKey), createPrivateKey(pem).equals(privateKey), createPublicKey(pem).equals(publicKey),
        createPrivateKey({ key: bytes, format: raw, asymmetricKeyType: kind, namedCurve: 'P-256' }).equals(privateKey), privateKey.asymmetricKeyType === kind]);
    }
    return made.flat().filter((one) => one !== true && one !== 'private')";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let odd: serde_json::Value = run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack));
  assert_eq!(odd, serde_json::json!([]));
}
