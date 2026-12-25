// `url.parse`, `url.resolve` and `url.format`. Run by `node_url_legacy.rs`, which
// compares with `url_legacy.node.json`, recorded from Node 27.
import url from 'node:url';

const seen = {};
const note = (name, run) => {
  let result;
  try {
    result = run();
    if (result && typeof result === 'object') result = { ...result, query: result.query && typeof result.query === 'object' ? { ...result.query } : result.query };
  } catch (error) {
    // The words for a malformed escape are the engine's.
    result = [error.name, error.code ?? null, error.name === 'URIError' ? null : error.message];
  }
  seen[name] = result === undefined ? null : result;
};

const URLS = [
  'http://a.com/b?c=d#e', '//some_path', 'HTTP://USER:PW@EXAMPLE.com:81/P?q', 'http://a@b@c/', 'http://a@b?@c', 'javascript:alert(1)',
  'http://x.y.com+a/b/c', 'file:///etc/passwd', 'file://localhost/etc', 'http:\\\\evil-phish\\foo.html#foo', 'mailto:foo@bar.com?subject=hello',
  '/a/b?c', 'a/b', '?x', '#y', '', 'http://[fe80::1]:80/', 'http://[fe80::1]', 'HtTp://x.y.cOm;a/b/c?d=e#f g<h>i', 'xmpp:user@host.com/res',
  'http://user:pass%40x@h/', 'http://bücher.example/', 'http:/baz/../foo/bar', 'http://a.com/\t\n x', 'coap:u:p@::1:61616/.well-known/r?n=T#c',
  'http://a.com:abc/', 'http://a.com:80:80/', 'http://-a.example.com/x y', 'git+http://user:pass@host/', 'dot.test://foo/bar', 'svn+ssh://foo/bar',
  '/multiple//slashes', 'http://%zz/', 'http://a%zz@b/', 'blob:https://a.com/x', '  http://trim.me/  ', 'http://a.com?q', 'http://a.com/%7C|"', 'ws://h',
  'x:y', 'http://exa mple/', 'http://127.0.0.1:8080/x', 'http://0x7f.1/', '//10.0.0.1/p',
];
const RELATIVE = [
  '..', '../..', './x', '../../../g', '.', '/', '//h2/p', 'http:', 'https:/x', 'http:g', '?a', '#z', 'g;x=1/../y', '../', 'x/.', 'mailto:o@p',
];
for (const one of URLS) {
  note(`parse ${one}`, () => url.parse(one));
  note(`parse with query ${one}`, () => url.parse(one, true));
  note(`parse with host ${one}`, () => url.parse(one, false, true));
}
for (const base of ['http://a.com/b/c/d?q#h', '/one/two/three', 'mailto:u@h', 'http://u:p@h.com:8/x/', 'a/b/../c', 'file:///x/y', '', 'g:h', 'http://a', '.']) {
  for (const one of [...URLS, ...RELATIVE]) note(`resolve ${base} | ${one}`, () => url.resolve(base, one));
}
for (const parts of [
  {}, { protocol: 'http', host: 'a', pathname: 'x' }, { hostname: '::1', port: 3, protocol: 'https:' }, { query: { a: [1, 2], b: 'c d' } },
  { search: 'a#b', hash: 'q' }, { slashes: true, host: 'h' }, { protocol: 'file', pathname: '/x' }, { pathname: 'a?b#c' }, { auth: 'a b:c@' },
]) note(`format ${JSON.stringify(parts)}`, () => url.format(parts));
for (const bad of [undefined, null, 1, true]) {
  note(`parse ${String(bad)} itself`, () => url.parse(bad));
  note(`format ${String(bad)} itself`, () => url.format(bad));
}

export default seen;
