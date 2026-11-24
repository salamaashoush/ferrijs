# ferrijs-serde

A serde `Serializer` and `Deserializer` over `rquickjs::Value`, so a host
converts between Rust types and JS values without a `serde_json::Value`
middle hop.

## Vendored

This is [rquickjs-serde](https://github.com/rquickjs/rquickjs-serde) at
`00ade68` (v0.6.1), Apache-2.0, by Emile Fugulin and The Javy Project
Developers. `LICENSE` and `NOTICE` are upstream's and stay.

It is vendored rather than depended on because upstream pins
`rquickjs ^0.12`, and a version requirement cannot be worked around: two
incompatible `rquickjs` in one graph means two incompatible `Value`
types, so `ferrijs` could not have upgraded to 0.13 at all while the
dependency stood. The code itself needed no changes for 0.13 or 0.14.

Kept byte-close to upstream so a re-sync stays a mechanical diff. Its own
`rustfmt.toml` disables formatting (the workspace `ignore` key is
nightly-only); pedantic clippy is off for the same reason.

## Local deltas

1. Crate renamed `rquickjs-serde` -> `ferrijs-serde`: the doc examples
   and one test-local JS variable name follow the crate name.
2. `Cargo.toml` takes its version, edition, repository and homepage from
   the workspace, and `rquickjs` from `[workspace.dependencies]` (0.14).
3. `de.rs`: five changes on the deserialize hot path, all
   behaviour-preserving. `Deserializer::from` no longer reserves a
   hundred slots for a stack that tracks nesting depth. `current_kv`
   holds only the value, because the key half was never read and
   building it cost a `JS_DupValue` and a `JS_DupContext` per property.
   `deserialize_any` answers a primitive-string map key before walking
   the type ladder. Map keys and string values reach the visitor through
   `visit_string` rather than `visit_str`, so the buffer is moved instead
   of copied. `MapAccess::pop` / `SeqAccess::pop` compare against
   `as_value()` instead of cloning the object to compare. Together these
   halve `value_to_json`.

4. `ser.rs`: recognize serde_json's tagged arbitrary-precision numbers
   when serializing structs and convert them to native JS numbers.
   Ordinary maps with the same key remain objects.

5. `de.rs`: proxy array lengths use JavaScript numeric coercion and
   `ToLength` clamping. Primitive lengths no longer panic in Rust, and
   object coercion preserves the `valueOf` receiver.

6. `ser.rs`: no integer is rounded and bytes are accepted. An `i64`,
   `u64`, `i128` or `u128` is a `number` while its magnitude is at most
   `Number.MAX_SAFE_INTEGER` and a `BigInt` past it; upstream lowered all
   four to `f64` (the 128-bit ones not at all). The rule is by value, not
   by type, so a `usize` length stays a `number` and only a value a
   `number` cannot hold changes. A `BigInt` past 64 bits is read back from
   its decimal literal, the engine having no wider constructor.
   `serialize_bytes` answers a `Uint8Array` where upstream refused it.

7. `de.rs`: an integer target (`i8` to `i128`, `u8` to `u128`) takes a
   primitive `BigInt` with a range check, from the engine's own decimal
   rendering, and an out-of-range one is an error naming the type. Any
   other value goes the untyped way, as before; `deserialize_any` still
   renders a `BigInt` as its string, so a `serde_json::Value` reads as it
   did. `i128` / `u128` targets also take a `number`, which upstream
   refused. `deserialize_bytes` / `deserialize_byte_buf` take the bytes
   of an `ArrayBuffer` or a `Uint8Array` (a `Buffer` among them), and
   anything else, an array of numbers say, the untyped way.
   `tests/bigint_and_bytes.rs` covers both deltas.

## Re-syncing

```
git clone --depth 1 https://github.com/rquickjs/rquickjs-serde
```

Diff `src/` against it and reapply the deltas. Upstream 0.8.0 requires
`rquickjs` 0.14, so the version pin no longer forces this vendor; deltas
3 to 7 do, and 0.8.0 still panics on a primitive proxy length. Once
upstream carries them, this crate can be dropped for the published one.
