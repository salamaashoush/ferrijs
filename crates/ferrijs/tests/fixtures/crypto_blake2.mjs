import crypto from 'node:crypto';
import { createHash } from 'node:crypto';

const results = [];
const scenario = async (name, fn) => {
  const log = [];
  try {
    await fn(log);
  } catch (e) {
    log.push(['threw', e && e.name, e && e.code, e && e.message]);
  }
  results.push([name, log]);
};
const caught = (fn) => {
  try {
    return ['ok', fn()];
  } catch (e) {
    return ['threw', e && e.name, e && e.code, e && e.message];
  }
};

await scenario('names', (log) => {
  for (const name of ['blake2b512', 'blake2s256', 'BLAKE2B512', 'blake2b-512', 'Blake2s-256']) {
    log.push([name, createHash(name).update('abc').digest('hex')]);
  }
});

await scenario('empty and multi-block input', (log) => {
  log.push(createHash('blake2b512').digest('hex'), createHash('blake2s256').digest('hex'));
  const long = 'a'.repeat(300);
  log.push(createHash('blake2b512').update(long).digest('hex'), createHash('blake2s256').update(long).digest('hex'));
  const chunked = createHash('blake2b512');
  for (let i = 0; i < 300; i += 7) chunked.update(long.slice(i, i + 7));
  log.push(chunked.digest('hex'));
});

await scenario('inputs', (log) => {
  log.push(createHash('blake2s256').update('68656c6c6f', 'hex').digest('hex'));
  log.push(createHash('blake2s256').update('aGVsbG8=', 'base64').digest('hex'));
  log.push(caught(() => createHash('blake2s256').update('hello', 'nope').digest('hex')));
  log.push(createHash('blake2b512').update(new Uint8Array([1, 2, 3])).update('é', 'latin1').digest('hex'));
  log.push(createHash('blake2b512').update(Buffer.from('hello')).digest('hex'));
  log.push(createHash('blake2b512').update(new DataView(new ArrayBuffer(3))).digest('hex'));
  log.push(createHash('blake2b512').update(new Uint16Array([0x0102, 0x0304]).subarray(1)).digest('hex'));
  log.push(caught(() => createHash('blake2b512').update(new ArrayBuffer(3))));
  log.push(caught(() => createHash('blake2b512').update(5)));
  log.push(caught(() => createHash('blake2b512').update()));
});

await scenario('outputs', (log) => {
  const digest = createHash('blake2s256').update('abc').digest();
  log.push(Buffer.isBuffer(digest), digest.length);
  log.push(createHash('blake2s256').update('abc').digest('base64'));
  log.push(createHash('blake2s256').update('abc').digest('base64url'));
  log.push(createHash('blake2s256').update('abc').digest('latin1').length);
  log.push(Buffer.isBuffer(createHash('blake2s256').digest('buffer')));
  log.push(caught(() => Buffer.isBuffer(createHash('blake2s256').digest('nope'))));
});

await scenario('finalized', (log) => {
  const hash = createHash('blake2b512');
  log.push(hash.update('a') === hash);
  hash.digest();
  log.push(caught(() => hash.digest()));
  log.push(caught(() => hash.update('b')));
});

await scenario('outputLength', (log) => {
  log.push(createHash('blake2b512', { outputLength: 64 }).update('abc').digest('hex'));
  log.push(createHash('blake2s256', { outputLength: 32 }).update('abc').digest('hex'));
  log.push(createHash('blake2b512', {}).digest().length);
  log.push(createHash('blake2b512', { outputLength: undefined }).digest().length);
  log.push(createHash('blake2b512', null).digest().length);
  log.push(createHash('blake2b512', 5).digest().length);
  for (const length of [32, 16, 1, 0, 65, -1, 1.5, '64', null, 2 ** 32, Infinity, NaN]) {
    log.push(caught(() => createHash('blake2b512', { outputLength: length }).digest().length));
  }
  for (const length of [16, 33]) {
    log.push(caught(() => createHash('blake2s256', { outputLength: length }).digest().length));
  }
});

await scenario('other names still reach the vendored hash', (log) => {
  log.push(createHash('sha256').update('abc').digest('hex'));
  log.push(crypto.createHash === createHash, crypto.createHash('blake2b512').update('abc').digest('hex').length);
});

export default results;
