// Which events come of a request and in what order, however it ends. Run by
// `node_http.rs`, which compares with `http_order.node.json`, recorded from Node 27.
import http from 'node:http';
import net from 'node:net';

const seen = {}; const log = []; const L = (n) => (...a) => log.push(n + (a[0]?.message ? ':' + a[0].message : ''));
const run=async(name,srv,cli)=>{log.length=0;const s=http.createServer(srv);await new Promise(r=>s.listen(0,'127.0.0.1',r));await cli(s.address().port);await new Promise(r=>setTimeout(r,60));seen[name]=[...log];s.closeAllConnections();s.close()};
 const ev=(o,p,l)=>l.forEach(e=>o.on(e,L(p+e)));
 const get=(port,o={},b)=>new Promise(r=>{const q=http.request({port,host:'127.0.0.1',agent:false,...o},x=>{x.resume();x.on('close',r)});q.on('error',()=>r());q.end(b)});
 await run('sync end',(q,r)=>{ev(r,'res ',['finish','close']);ev(q,'req ',['end','close']);r.end()},p=>get(p));
 await run('late end',(q,r)=>{ev(r,'res ',['finish','close']);ev(q,'req ',['end','close']);setTimeout(()=>r.end(),5)},p=>get(p));
 await run('unread body',(q,r)=>{ev(r,'res ',['finish','close']);ev(q,'req ',['end','close']);r.end()},p=>get(p,{method:'POST'},'x'));
 await run('read body',(q,r)=>{ev(r,'res ',['finish','close']);ev(q,'req ',['data','end','close']);q.on('end',()=>r.end())},p=>get(p,{method:'POST'},'x'));
 await run('server destroys res',(q,r)=>{ev(r,'res ',['error','finish','close']);ev(q,'req ',['aborted','error','end','close']);r.write('x',L('cb'));r.destroy(new Error('d'));log.push(r.destroyed,r.closed,String(r.errored))},p=>get(p));
 await run('client leaves',(q,r)=>{ev(r,'res ',['error','finish','close']);ev(q,'req ',['aborted','error','end','close']);r.write('x')},p=>new Promise(r=>{const q=http.get({port:p,host:'127.0.0.1',agent:false},x=>{ev(x,'in ',['aborted','error','end','close']);x.destroy();setTimeout(r,30)});ev(q,'out ',['abort','error','close'])}));
 await run('client leaves mid body',(q,r)=>{ev(r,'res ',['error','finish','close']);ev(q,'req ',['aborted','error','end','close']);q.resume()},p=>new Promise(r=>{const c=net.connect(p,'127.0.0.1',()=>{c.write('POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 9\r\n\r\nabc');setTimeout(()=>{c.destroy();r()},10)})}));
 for(const how of ['abort','destroy','destroy err'])await run('request '+how,(q,r)=>{setTimeout(()=>r.end(),20)},p=>new Promise(r=>{const q=http.get({port:p,host:'127.0.0.1',agent:false});ev(q,'out ',['abort','error','close','socket']);how=='abort'?q.abort():q.destroy(how=='destroy err'?new Error('mine'):undefined);log.push(q.destroyed,q.aborted);setTimeout(r,30)}));
 await run('late abort',(q,r)=>{},p=>new Promise(r=>{const q=http.get({port:p,host:'127.0.0.1',agent:false});ev(q,'out ',['abort','error','close']);setTimeout(()=>q.abort(),10);setTimeout(r,30)}));
 for(const e of [new Error('Oops'),undefined])await run('socket dies '+!!e,()=>{},p=>new Promise(r=>{const q=http.get({createConnection(){const s=new net.Socket();process.nextTick(()=>s.destroy(e));return s}});ev(q,'out ',['abort','error','close']);q.abort();setTimeout(r,20)}));
 await run('refused',()=>{},p=>new Promise(r=>{const q=http.get({port:1,host:'127.0.0.1',agent:false});ev(q,'out ',['error','close']);q.on('close',()=>setTimeout(r,20))}));
 await run('write after end',(q,r)=>{ev(r,'res ',['error','finish','close']);r.end('a');log.push(r.write('b',L('cb')));r.end(L('end again'))},p=>get(p));
export default seen;
