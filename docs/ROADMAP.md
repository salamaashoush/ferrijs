# Roadmap

What is decided and not yet done. What changed already is in
[UPGRADING.md](UPGRADING.md), and what is missing on purpose in
`crates/ferrijs-std/README.md`.

## HTTP/2

`node:http2` has its constants and refuses to connect. The plan is a client and a server
over the [`h2`](https://docs.rs/h2) crate:

- `h2` does the framing, the header compression and the flow control. It adds about
  330 KB to a stripped binary and two crates to the graph, itself and `fnv`.
- It is behind a feature named `http2`, on top of `net`, so that a host that does not name
  it pays nothing. With `tls`, a client that offers `h2` may then be given it.
- The checks are those of `node:net`: a session is dialled and listened for under the
  `net` grant.
- Sessions and streams are Rust classes over the streams that `node:http` has, and the
  compatibility API (`Http2ServerRequest`, `Http2ServerResponse`) comes after them.
- Node's own tests, `test-http2-*`, say what is done.
