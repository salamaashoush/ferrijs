const q=f=>{try{const r=f();
return typeof r==='string'?escape(r):r}catch(e){return e.name+'|'+e.code+'|'+e.message}};

const u=(...a)=>new Uint8Array(a);
const out=[];

for(const l of ['utf8','UTF-8 ','\tutf-8','hex','base64','buffer','ascii','latin1','utf-16','utf-16be','unicodefffe','ucs-2','windows-1252','iso-8859-1','x','',null,1,undefined,{}])out.push(q(()=>{const d=new TextDecoder(l);
return [d.encoding,d.fatal,d.ignoreBOM]}));

for(const o of [null,undefined,1,'a',{},{fatal:1},{ignoreBOM:'x'},[],()=>1])out.push(q(()=>{const d=new TextDecoder('utf-8',o);
return [d.fatal,d.ignoreBOM]}));

out.push(q(()=>TextDecoder('utf8')),TextDecoder.length,TextDecoder.name,Object.getOwnPropertyNames(TextDecoder.prototype).sort(),q(()=>TextDecoder.prototype.encoding),q(()=>TextDecoder.prototype.decode.call({})),q(()=>TextDecoder.prototype.fatal),TextDecoder.prototype.decode.length,Object.prototype.toString.call(new TextDecoder()));

const d=Object.getOwnPropertyDescriptors(TextDecoder.prototype);
for(const k of ['decode','encoding','fatal'])out.push([k,d[k].enumerable,d[k].configurable,typeof d[k].get,d[k].get?.name]);

const ins=[u(),u(97,98),u(0xc3,0xa9),u(0xe2,0x82),u(0xff,0xfe,97,0),u(0xef,0xbb,0xbf,97),u(0xef,0xbb),u(0x80,0x9f,0x81,0xe9),u(0x3d,0xd8,0x4d,0xdc),u(0x3d,0xd8,0x61,0),u(0xd8,0x3d,0xdc,0x4d),u(0xf0,0x9f,0x91),u(1,2,3),u(0xed,0xa0,0x80,97),new DataView(new ArrayBuffer(3)),new ArrayBuffer(2),new Uint16Array([97,98]),new SharedArrayBuffer(2)];

for(const e of ['utf-8','utf-16le','utf-16be','latin1'])for(const o of [{},{fatal:true},{ignoreBOM:true}])for(const i of ins)out.push(q(()=>new TextDecoder(e,o).decode(i)));

for(const o of [null,1,'x',{stream:0},{stream:'y'}])out.push(q(()=>new TextDecoder().decode(u(0xe2,0x82),o)));

for(const e of ['utf-8','utf-16le','utf-16be','latin1'])for(const o of [{},{fatal:true},{ignoreBOM:true}])for(const seq of [[0xef,0xbb,0xbf,97],[0xe2,0x82,0xac],[0xe2,97],[0xf0,0x9f,0x91,0x8d,0xe2],[0xff,0xfe,0x3d,0xd8,0x4d,0xdc,97],[0xfe,0xff,0xd8,0x3d,0xdc,0x4d],[0xe0,0x80,0x80],[0x3d,0xd8,0x61,0]])for(const n of [1,2,3]){const dec=new TextDecoder(e,o);
const r=[];
for(let i=0;i<seq.length;i+=n)r.push(q(()=>dec.decode(u(...seq.slice(i,i+n)),{stream:true})));
r.push(q(()=>dec.decode()),q(()=>dec.decode(u(0xef,0xbb,0xbf,98))));
out.push(r)}
const en=new TextEncoder();
out.push(TextEncoder.length,q(()=>TextEncoder()),en.encoding,[...en.encode()],[...en.encode(null)],[...en.encode('\ud800a')]);

for(const [s,n] of [['a€b',2],['a€b',4],['😀x',3],['😀x',5],['\ud800',3],['abc',0],['é'.repeat(5),7]]){const b=new Uint8Array(n);
out.push([en.encodeInto(s,b),[...b]])}
for(const a of [[1,u(1)],['a'],['a',1],['a',new ArrayBuffer(1)],['a',new Uint16Array(1)],[]])out.push(q(()=>en.encodeInto(...a)));

out.push(Object.getOwnPropertyNames(TextEncoder.prototype).sort());

return out;
