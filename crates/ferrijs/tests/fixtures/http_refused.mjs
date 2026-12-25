// Heads and bodies that two programs could read differently, and what of them reaches
// a handler. Run by `node_http.rs`, which compares with `http_refused.node.json`,
// recorded from Node 27.
import http from 'node:http';
import net from 'node:net';

const seen = {};
const cases={
 'lf in value':'GET / HTTP/1.1\r\nHost: localhost\r\nDummy: x\nContent-Length: 23\r\n\r\nGET / HTTP/1.1\r\nDummy: GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n',
 'lf te':'POST / HTTP/1.1\r\nHost: localhost\r\nx:x\nTransfer-Encoding: chunked\r\n\r\n1\r\nA\r\n0\r\n\r\n',
 'cr te':'POST / HTTP/1.1\r\nHost: localhost\r\nx:\rTransfer-Encoding: chunked\r\n\r\n1\r\nA\r\n0\r\n\r\n',
 'cr in value':'GET / HTTP/1.1\r\nHost: localhost\r\nDummy: x\rContent-Length: 23\r\n\r\n',
 'bare lf lines':'GET / HTTP/1.1\nHost: localhost\n\n',
 'folded':'GET / HTTP/1.1\r\nHost: localhost\r\nA: b\r\n c\r\n\r\n',
 'space colon':'GET / HTTP/1.1\r\nHost: localhost\r\nA : b\r\n\r\n',
 'chunkedchunked':'POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunkedchunked\r\n\r\n1\r\nA\r\n0\r\n\r\n',
 'both':'POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\nContent-Length: 1\r\n\r\n1\r\nA\r\n0\r\n\r\n',
 'two hosts':'GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n',
 'neg len':'POST / HTTP/1.1\r\nHost: a\r\nContent-Length: -1\r\n\r\n', 'plus len':'POST / HTTP/1.1\r\nHost: a\r\nContent-Length: +1\r\n\r\na', 'len list':'POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1, 1\r\n\r\na',
 'chunk lf':'POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n1\nA\n0\n\n', 'chunk ext':'POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n1;a=b\r\nA\r\n0\r\n\r\n', 'chunk ext bad':'POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n1;a\nb\r\nA\r\n0\r\n\r\n', 'chunk space':'POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n1 \r\nA\r\n0\r\n\r\n',
 '900 headers':'GET / HTTP/1.1\r\nHost: a\r\n'+'a:b\r\n'.repeat(900)+'\r\n','1500 headers':'GET / HTTP/1.1\r\nHost: a\r\n'+'a:b\r\n'.repeat(1500)+'\r\n','2500 headers':'GET / HTTP/1.1\r\nHost: a\r\n'+'a:b\r\n'.repeat(2500)+'\r\n',
 'http 2.0':'GET / HTTP/2.0\r\nHost: a\r\n\r\n','http 1.2':'GET / HTTP/1.2\r\nHost: a\r\n\r\n','no version':'GET /\r\n\r\n','lead crlf':'\r\n\r\nGET / HTTP/1.1\r\nHost: a\r\n\r\n','nul':'GET / HTTP/1.1\r\nHost: a\r\nA: \0\r\n\r\n','del name':'GET / HTTP/1.1\r\nHost: a\r\nA\x7f: 1\r\n\r\n','tab url':'GET /\t HTTP/1.1\r\nHost: a\r\n\r\n','trail':'GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\nxx'};
for(const opt of [{}, {max:2}])for(const [n,m] of Object.entries(cases)){let hits=[];const s=http.createServer((q,r)=>{let b='';q.on('data',d=>b+=d).on('end',()=>r.end('ok')).on('error',()=>{});hits.push(q.method+' '+q.url+' '+q.rawHeaders.length)});if(opt.max)s.maxHeadersCount=opt.max;let ce='';s.on('clientError',(e,k)=>{ce=e.code;k.destroy()});await new Promise(r=>s.listen(0,'127.0.0.1',r));await new Promise(r=>{const c=net.connect(s.address().port,'127.0.0.1');c.on('close',r).on('error',()=>{}).on('data',()=>{});c.write(m,'latin1');setTimeout(()=>c.destroy(),25)});if(!hits.length||!ce)seen[(opt.max?'max ':'')+n]=hits;s.closeAllConnections();s.close()}
export default seen;
