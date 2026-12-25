const z = require('node:zlib');
const text = Buffer.from('hello '.repeat(5000));
const file = z.gzipSync(text);
const nothing = z.gzipSync('');
const with_ = (at, byte) => { const copy = Buffer.from(file); copy[at < 0 ? copy.length + at : at] = byte; return copy };
const said = (run) => { try { const out = run(); return [out.length, out.subarray(0, 8).toString()] } catch (error) { return [error.code, error.errno, error.message] } };
const files = [
  file, nothing, Buffer.concat([file, nothing]), Buffer.concat([file, file]), Buffer.concat([file, Buffer.alloc(9)]),
  Buffer.concat([file, Buffer.from('zz')]), file.subarray(0, -1), file.subarray(0, -8), file.subarray(0, 20), file.subarray(0, 9),
  Buffer.alloc(0), with_(-1, 9), with_(-8, 9), with_(3, 8), with_(2, 7), with_(15, 255), with_(0, 1),
];
return files.flatMap((one) => [said(() => z.gunzipSync(one)), said(() => z.unzipSync(one)), said(() => z.gunzipSync(one, { maxOutputLength: 100 }))]);
