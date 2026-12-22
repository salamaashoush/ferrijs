# ferrijs-serde

A serde `Serializer` and `Deserializer` over `rquickjs::Value`, so a host
converts between Rust types and JS values without a `serde_json::Value`
middle hop.

## Numbers and bytes

- An integer is a `number` while its magnitude is at most
  `Number.MAX_SAFE_INTEGER` and a `BigInt` past it. The rule is by value, not
  by type, so a `usize` length stays a `number`.
- An integer target takes a `BigInt` with a range check; one out of range is an
  error that names the type. An untyped target reads a `BigInt` as its decimal
  string.
- Bytes serialize to a `Uint8Array`, and are read from an `ArrayBuffer` or a
  `Uint8Array`, a `Buffer` among them.
- serde_json's arbitrary-precision numbers become native numbers. A map that
  merely has the same key stays an object.

## Origin

Taken from [rquickjs-serde](https://github.com/rquickjs/rquickjs-serde) 0.6.1
(Apache-2.0, by Emile Fugulin and The Javy Project Developers) and modified here
since. `LICENSE` and `NOTICE` go with it.
