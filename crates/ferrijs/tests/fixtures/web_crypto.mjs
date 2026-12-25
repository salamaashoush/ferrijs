const s = crypto.subtle; const results = []; const b=(n,z=1)=>new Uint8Array(n).fill(z); const hx=x=>Buffer.from(x).toString('hex');
const show=v=>v instanceof ArrayBuffer?hx(v).slice(0,64)+':'+v.byteLength:v instanceof CryptoKey?`K(${v.type},${v.extractable},${JSON.stringify(v.algorithm,(k,x)=>x instanceof Uint8Array?hx(x):x)},${v.usages})`:v&&v.publicKey?show(v.publicKey)+show(v.privateKey):v&&v.sharedKey?'enc '+Object.keys(v)+v.ciphertext.byteLength:v&&v.ciphertext?'enc '+Object.keys(v)+v.ciphertext.byteLength:JSON.stringify(v);
const t=async(n,f)=>{let r;try{r=show(await f())}catch(e){r='!! '+e.name+' | '+e.message+(e.code&&typeof e.code=='string'?' | '+e.code:'')}results.push([n, r]) };
const A={aes:{name:'AES-GCM',length:128},hmac:{name:'HMAC',hash:'SHA-256'},rsa:{name:'RSASSA-PKCS1-v1_5',modulusLength:2048,publicExponent:new Uint8Array([1,0,1]),hash:'SHA-256'},ec:{name:'ECDSA',namedCurve:'P-256'},dh:{name:'ECDH',namedCurve:'P-256'}};
await t('noargs',()=>s.digest());await t('one arg',()=>s.digest('SHA-256'));await t('bad data',()=>s.digest('SHA-256','a'));await t('bad alg',()=>s.digest('NOPE',b(1)));await t('alg num',()=>s.digest(5,b(1)));await t('alg {}',()=>s.digest({},b(1)));await t('alg null',()=>s.digest(null,b(1)));await t('md5',()=>s.digest('MD5',b(1)));await t('this',()=>s.digest.call({}, 'SHA-256', b(1)));
for(const [n,a,u] of [['aes',A.aes,['encrypt']],['aes nousage',A.aes,[]],['aes badusage',A.aes,['sign']],['aes enumusage',A.aes,['nope']],['aes len',{name:'AES-GCM',length:100},['encrypt']],['aes nolen',{name:'AES-GCM'},['encrypt']],['aes len str',{name:'AES-GCM',length:'abc'},['encrypt']],['aes len big',{name:'AES-GCM',length:70000},['encrypt']],['hmac',A.hmac,['sign']],['hmac nohash',{name:'HMAC'},['sign']],['hmac badhash',{name:'HMAC',hash:'MD5'},['sign']],['hmac len',{name:'HMAC',hash:'SHA-1',length:100},['sign']],['hmac len0',{name:'HMAC',hash:'SHA-1',length:0},['sign']],['hmac512',{name:'HMAC',hash:'SHA-512'},['verify','sign','sign']],['rsa',A.rsa,['sign','verify']],['rsa nousage',A.rsa,[]],['rsa verify only',A.rsa,['verify']],['rsa e',{...A.rsa,publicExponent:new Uint8Array([2])},['sign']],['rsa oaep',{...A.rsa,name:'rsa-oaep'},['encrypt','decrypt','wrapKey','unwrapKey']],['ec',A.ec,['sign','verify']],['ec curve',{name:'ECDSA',namedCurve:'nope'},['sign']],['ec nocurve',{name:'ECDSA'},['sign']],['ecdh',A.dh,['deriveBits','deriveKey']],['ecdh nousage',A.dh,[]],['ed','Ed25519',['sign']].flat().length>3?0:['ed','Ed25519',['sign','verify']],['x','X25519',['deriveBits']],['mldsa','ML-DSA-44',['sign','verify']],['mlkem','ML-KEM-768',['encapsulateBits','decapsulateBits']],['hyb','MLKEM768-X25519',['encapsulateKey','decapsulateKey']],['cc','ChaCha20-Poly1305',['encrypt']],['hkdf gen','HKDF',['deriveBits']],['kw',{name:'AES-KW',length:256},['wrapKey','unwrapKey']]].filter(Boolean)) await t('gen '+n,()=>s.generateKey(a,true,u));
const g=(a,u)=>s.generateKey(a,true,u);const gcm=await g(A.aes,['encrypt','decrypt','wrapKey','unwrapKey']),hm=await g(A.hmac,['sign','verify']),ec=await g(A.ec,['sign','verify']),dh=await g(A.dh,['deriveBits','deriveKey']),ed=await g('Ed25519',['sign','verify']),x=await g('X25519',['deriveBits','deriveKey']),rsa=await g(A.rsa,['sign','verify']),oaep=await g({...A.rsa,name:'RSA-OAEP'},['encrypt','decrypt']),nx=await s.generateKey(A.aes,false,['encrypt']),mk=await g('ML-KEM-768',['encapsulateBits','decapsulateBits','encapsulateKey','decapsulateKey']),md=await g('ML-DSA-65',['sign','verify']);
// These numbers go in as few bytes as they fit in, so one key in 256 has one that is shorter.
const least=(r,k)=>{if(r.kty!=='RSA'||!['d','dp','dq','qi'].includes(k))return;const bytes=Buffer.from(r[k],'base64url');return bytes[0]!==0&&bytes.length<=(k=='d'?256:128)?'least':'padded'};
for(const [n,k] of Object.entries({gcm,hm,ecpub:ec.publicKey,ecpriv:ec.privateKey,edpub:ed.publicKey,edpriv:ed.privateKey,rsapub:rsa.publicKey,rsapriv:rsa.privateKey,nx,mkpub:mk.publicKey,mkpriv:mk.privateKey,mdpriv:md.privateKey}))for(const f of ['raw','spki','pkcs8','jwk','raw-secret','raw-public','raw-seed','nope'])await t(`exp ${n} ${f}`,async()=>{const r=await s.exportKey(f,k);return r instanceof ArrayBuffer?(n=='rsapriv'?'bytes':r.byteLength):Object.entries(r).map(([k,v])=>k+':'+(least(r,k)??(typeof v=='string'&&v.length>12?v.length:JSON.stringify(v))))});
await t('exp nokey',()=>s.exportKey('raw',{}));
const im=(...a)=>s.importKey(...a);
for(const [n,a] of Object.entries({aes:['raw',b(16),'AES-GCM',true,['encrypt']],'aes bad':['raw',b(15),'AES-GCM',true,['encrypt']],'aes nousage':['raw',b(16),'AES-GCM',true,[]],'aes spki':['spki',b(16),'AES-GCM',true,['encrypt']],'aes jwkdata':['jwk',b(16),'AES-GCM',true,['encrypt']],'jwk kty':['jwk',{kty:'RSA',k:'AA'},'AES-GCM',true,['encrypt']],'jwk nok':['jwk',{kty:'oct'},'AES-GCM',true,['encrypt']],'jwk len':['jwk',{kty:'oct',k:'AA'},'AES-GCM',true,['encrypt']],'jwk alg':['jwk',{kty:'oct',k:'AAAAAAAAAAAAAAAAAAAAAA',alg:'A256GCM'},'AES-GCM',true,['encrypt']],'jwk ok':['jwk',{kty:'oct',k:'AAAAAAAAAAAAAAAAAAAAAA',alg:'A128GCM'},'AES-GCM',true,['encrypt']],'jwk ext':['jwk',{kty:'oct',k:'AAAAAAAAAAAAAAAAAAAAAA',ext:false},'AES-GCM',true,['encrypt']],'jwk ops':['jwk',{kty:'oct',k:'AAAAAAAAAAAAAAAAAAAAAA',key_ops:['decrypt']},'AES-GCM',true,['encrypt']],'jwk dupops':['jwk',{kty:'oct',k:'AAAAAAAAAAAAAAAAAAAAAA',key_ops:['encrypt','encrypt']},'AES-GCM',true,['encrypt']],'jwk use':['jwk',{kty:'oct',k:'AAAAAAAAAAAAAAAAAAAAAA',use:'sig'},'AES-GCM',true,['encrypt']],'hmac':['raw',b(10),A.hmac,true,['sign']],'hmac0':['raw',b(0),A.hmac,true,['sign']],'hmac len':['raw',b(10),{...A.hmac,length:79},true,['sign']],'hmac len bad':['raw',b(10),{...A.hmac,length:64},true,['sign']],'hmac jwkalg':['jwk',{kty:'oct',k:'AAAA',alg:'HS1'},A.hmac,true,['sign']],'hkdf':['raw',b(5),'HKDF',false,['deriveBits']],'hkdf ext':['raw',b(5),'HKDF',true,['deriveBits']],'hkdf nousage':['raw',b(5),'HKDF',false,[]],'pbkdf2 jwk':['jwk',{kty:'oct',k:'AA'},'PBKDF2',false,['deriveBits']],'ec raw bad':['raw',b(65,4),A.ec,true,['verify']],'ec raw sign':['raw',b(65,4),A.ec,true,['sign']],'ec spki bad':['spki',b(9),A.ec,true,['verify']],'ec pkcs8 bad':['pkcs8',b(9),A.ec,true,['sign']],'ec pkcs8 usage':['pkcs8',b(9),A.ec,true,['verify']],'ed raw':['raw',b(32),'Ed25519',true,['verify']],'ed raw 31':['raw',b(31),'Ed25519',true,['verify']],'ed jwk crv':['jwk',{kty:'OKP',crv:'X25519',x:'AA'},'Ed25519',true,['verify']],'x raw':['raw',b(32),'X25519',true,[]],'x raw usage':['raw',b(32),'X25519',true,['deriveBits']],'rsa spki bad':['spki',b(9),A.rsa,true,['verify']],'rsa raw':['raw',b(9),A.rsa,true,['verify']],'format':['nope',b(16),'AES-GCM',true,['encrypt']],'cc raw':['raw',b(32),'ChaCha20-Poly1305',true,['encrypt']],'cc rawsecret':['raw-secret',b(32),'ChaCha20-Poly1305',true,['encrypt']],'mk raw':['raw-public',b(5),'ML-KEM-768',true,['encapsulateBits']],'mk seed':['raw-seed',b(64),'ML-KEM-768',true,['decapsulateBits']],'mk seed bad':['raw-seed',b(63),'ML-KEM-768',true,['decapsulateBits']]})) await t('imp '+n,()=>im(...a));
const ops={'enc iv':['encrypt',{name:'AES-GCM'},gcm,b(1)],'enc iv0':['encrypt',{name:'AES-GCM',iv:b(0)},gcm,b(1)],'enc tag':['encrypt',{name:'AES-GCM',iv:b(12),tagLength:33},gcm,b(1)],'enc mismatch':['encrypt',{name:'AES-CBC',iv:b(16)},gcm,b(1)],'enc usage':['decrypt',{name:'AES-GCM',iv:b(12)},nx,b(20)],'dec short':['decrypt',{name:'AES-GCM',iv:b(12)},gcm,b(5)],'dec bad':['decrypt',{name:'AES-GCM',iv:b(12)},gcm,b(50)],'enc hmac':['encrypt','HMAC',hm,b(1)],'enc nokey':['encrypt',{name:'AES-GCM',iv:b(12)},{},b(1)],'sign usage':['sign','HMAC',nx,b(1)],'sign nohash':['sign','ECDSA',ec.privateKey,b(1)],'sign pub':['sign',{name:'ECDSA',hash:'SHA-256'},ec.publicKey,b(1)],'verify priv':['verify',{name:'ECDSA',hash:'SHA-256'},ec.privateKey,b(1),b(1)],'verify short':['verify',{name:'ECDSA',hash:'SHA-256'},ec.publicKey,b(1),b(1)],'verify ed short':['verify','Ed25519',ed.publicKey,b(1),b(1)],'verify hm short':['verify','HMAC',hm,b(1),b(1)],'oaep long':['encrypt','RSA-OAEP',oaep.publicKey,b(300)],'oaep bad':['decrypt','RSA-OAEP',oaep.privateKey,b(256)],'dh null':['deriveBits',{name:'ECDH',public:dh.publicKey},dh.privateKey,null],'dh 0':['deriveBits',{name:'ECDH',public:dh.publicKey},dh.privateKey,0],'dh 257':['deriveBits',{name:'ECDH',public:dh.publicKey},dh.privateKey,257],'dh 100':['deriveBits',{name:'ECDH',public:dh.publicKey},dh.privateKey,100],'dh nopub':['deriveBits',{name:'ECDH'},dh.privateKey,8],'dh privpub':['deriveBits',{name:'ECDH',public:dh.privateKey},dh.privateKey,8],'dh other':['deriveBits',{name:'ECDH',public:x.publicKey},dh.privateKey,8],'dh baspub':['deriveBits',{name:'ECDH',public:dh.publicKey},dh.publicKey,8],'encap':['encapsulateBits','ML-KEM-768',mk.publicKey],'encap priv':['encapsulateBits','ML-KEM-768',mk.privateKey],'encapkey':['encapsulateKey','ML-KEM-768',mk.publicKey,'AES-GCM',true,['encrypt']],'decap bad':['decapsulateBits','ML-KEM-768',mk.privateKey,b(5)],'getpub':['getPublicKey',ec.privateKey,['verify']],'getpub pub':['getPublicKey',ec.publicKey,['verify']],'getpub usage':['getPublicKey',ec.privateKey,['sign']],'getpub aes':['getPublicKey',gcm,[]],'wrap':['wrapKey','raw',hm,gcm,{name:'AES-GCM',iv:b(12)}],'wrap nx':['wrapKey','raw',nx,gcm,{name:'AES-GCM',iv:b(12)}],'unwrap bad':['unwrapKey','raw',b(40),gcm,{name:'AES-GCM',iv:b(12)},'AES-GCM',true,['encrypt']],'pss salt':['sign',{name:'RSA-PSS',saltLength:32},rsa.privateKey,b(1)],'mldsa ctx':['sign',{name:'ML-DSA-65',context:b(300)},md.privateKey,b(1)]};
for(const [n,[m,...a]] of Object.entries(ops)) await t('op '+n,async()=>{const r=await s[m](...a);return r instanceof ArrayBuffer?'len '+r.byteLength:r});
const hk=await im('raw',b(16),'HKDF',false,['deriveBits','deriveKey']),pk=await im('raw',b(16),'PBKDF2',false,['deriveBits','deriveKey']);const H={name:'HKDF',hash:'SHA-256',salt:b(4),info:b(3)},P={name:'PBKDF2',hash:'SHA-512',salt:b(4),iterations:3};
for(const [n,a] of Object.entries({hk:[H,hk,256],'hk null':[H,hk,null],'hk 0':[H,hk,0],'hk 7':[H,hk,7],'hk big':[H,hk,255*256+8],'hk noinfo':[{...H,info:undefined},hk,8],pk:[P,pk,200],'pk 0it':[{...P,iterations:0},pk,8],'pk null':[P,pk],'pk 0':[P,pk,0]}))await t('derive '+n,()=>s.deriveBits(...a));
for(const [n,a] of Object.entries({aes:[H,hk,A.aes,true,['encrypt']],hmac:[H,hk,A.hmac,true,['sign']],'hmac 0':[H,hk,{...A.hmac,length:0},true,['sign']],'aes bad':[H,hk,{name:'AES-GCM',length:5},true,['encrypt']],ec:[H,hk,A.ec,true,['sign']],nousage:[H,hk,A.aes,true,[]],hkdf:[P,pk,'HKDF',false,['deriveBits']]}))await t('derkey '+n,()=>s.deriveKey(...a));
for(const a of [['digest','SHA-256'],['digest','nope'],['encrypt','AES-GCM'],['encrypt',{name:'AES-GCM',iv:b(12)}],['generateKey',A.ec],['generateKey',{name:'AES-CBC',length:5}],['sign','Ed25519'],['deriveBits',H,8],['deriveBits',H,7],['deriveKey',H,A.aes],['importKey','X25519'],['exportKey','HKDF'],['wrapKey',{name:'AES-GCM',iv:b(12)},'AES-GCM'],['nope','SHA-1'],['getPublicKey','ECDSA'],['encapsulateBits','ML-KEM-768'],['encapsulateKey','ML-KEM-768','AES-GCM']])await t('sup '+a[0]+' '+JSON.stringify(a[1]),()=>SubtleCrypto.supports(...a));
const B=(n,z)=>Uint8Array.from({length:n},(_, i)=>i*7+z); const h=b=>Buffer.from(b).toString('hex');const o=[];
for(const kl of [16,24,32]){const k=B(kl,3);const I=(n,u)=>s.importKey('raw',k,n,false,u);const cbc=await I('AES-CBC',['encrypt']),ctr=await I('AES-CTR',['encrypt']),gcm=await I('AES-GCM',['encrypt']),kw=await I('AES-KW',['wrapKey']);
for(const n of [0,1,15,16,17,100,5000]){const d=B(n,9);o.push(`cbc ${kl} ${n} ${h(await s.encrypt({name:'AES-CBC',iv:B(16,1)},cbc,d))}`);for(const b of [128,64,20])o.push(`ctr${b} ${kl} ${n} ${h(await s.encrypt({name:'AES-CTR',counter:new Uint8Array(16).fill(255),length:b},ctr,d))}`);
for(const iv of [12,1,16,60])for(const t of [16,12,4])o.push(`gcm ${kl} ${n} ${iv} ${t} ${h(await s.encrypt({name:'AES-GCM',iv:B(iv,5),additionalData:B(n%37,2),tagLength:t*8},gcm,d))}`);
if(n>=16&&n%8==0){const x=await s.importKey('raw',d,{name:'HMAC',hash:'SHA-256'},true,['sign']);o.push(`kw ${kl} ${n} ${h(await s.wrapKey('raw',x,kw,'AES-KW'))}`)}}}
const cc=await s.importKey('raw-secret',B(32,3),'ChaCha20-Poly1305',false,['encrypt']);for(const n of [0,5,1000])o.push(`cc ${n} ${h(await s.encrypt({name:'ChaCha20-Poly1305',iv:B(12,5),additionalData:B(9,2)},cc,B(n,9)))}`);
for(const nm of ['512','768','1024'])for(let i=0;i<20;i++){const k=await s.importKey('raw-seed',B(64,i),'ML-KEM-'+nm,true,['decapsulateBits']);const p=await s.getPublicKey(k,['encapsulateBits']);o.push(`mlkem ${nm} ${i} ${h(await s.exportKey('raw-public',p))}`)}

for (const [name, extra] of [['SHA-1', {}], ['SHA-256', {}], ['SHA-384', {}], ['SHA-512', {}], ['SHA3-256', {}], ['SHA3-384', {}], ['SHA3-512', {}],
  ['TurboSHAKE128', { outputLength: 1600 }], ['TurboSHAKE256', { outputLength: 1600, domainSeparation: 7 }], ['cSHAKE128', { outputLength: 256 }],
  ['KT128', { outputLength: 512, customization: B(9, 1) }], ['KT256', { outputLength: 512 }]]) {
  for (const n of [0, 1, 135, 136, 137, 168, 8192, 8193, 20000]) o.push([name, n, h(await s.digest({ name, ...extra }, B(n, 3)))].join(' '));
}
const vectors = {};
for (const line of o) {
  const kind = line.slice(0, line.indexOf(' '));
  vectors[kind] = h(await s.digest('SHA-256', new TextEncoder().encode((vectors[kind] ?? '') + line)));
}
results.push(...Object.entries(vectors));
// What Node encrypted, and pairs that it made.
const FIXTURE = {
 "rsa": {
  "kty": "RSA",
  "n": "lqFv76IVqhB9-JqcOS7vRXElUfO_h3VmNEK-qMjSYoV-j2yS7F2ZUbs_K97gCyCWvdMR236RJmXweLBxwdGrEQhMdMPKxueNPe0ZyZrOr_s5sQc4mN2n4lyhKkEgF-0DCeqnGcJ8w1u-hRbzD4DDedyxqqFlqGKNAqs5154kBvKKnY8q4AOUO3w-tRhIZBfcKfRq3SKP5ZfuSeK-Ftscvk1THX7srupon7IFgdSaFSAjwQJVdzxN6f4TZo3C5KzspXP_554d_0UIrCHqY8nhCGFHGAa-D2k2JfjLebHRecXX5tjtVOYjyH1pR3wrtUBkFykBmmgv2rrhNZ8iB1ygaw",
  "e": "AQAB",
  "d": "BluwIY8CQm3JyMmgmIVTp5G8FTZ9uiu0HGFI3PpabxAwJGuyfp8AzsNhn5TGeOcaQHmoAk-DCaTkk_jsBFYOVidh2s087PfEgtL-81SWhDUi3UcZwNIdDmAB6Ypa3sesCNTKfZAzu1H5u8fD4L6lrFTVfFytsYA0xY0RYaQ_jw9zNRiT_nId1MC9Z-YgaqHWAs1eiOHEkr0xUst1stDsNG8UC9O4a1MXNQ9gca-ebSmn_o0KWJbge8mr_0er-0P64knjf7jOs4jdXp_JdyXflAJlCESRi_szCsEgZyN5xgsAnEsMScG4MCGiDNzVguitIxvJjo7OsV727cR3KjJoCQ",
  "p": "1QGS-_F3BbjeVWE_7qGIkC-7v33q54rRDesbq4yKzRZ-OTx5zuPYVG-q7s8_f-nUX49HGvEm3GtBE6cwJ7wHtCa2y0zS3uTaoctSlQ2CiREgEmD9uZuxahthwx7GErtnPEbXvGypGi6-3j7El8oLreQjN3Uzg-OF1sDOvUXZJfc",
  "q": "tQjNePZviOh7mEOR_XT8nv1VJBWOsmUKLdQUDU01uBIc2l-jVtNKWz7PpACWwe-Rf0M_0aWmipLtwd9qYii90qTbNWGLUrC2Q4NUJxKJuJb7w-hVwFJVhBw4CjZY87DhF6JB2r0NQq51kqtKvtnSVgm5sKI55H3q02tG0mMJrC0",
  "dp": "VgxTv3m1VldvYdhuhk01KOJPmzUX7z-x4kiHHg8hh2Y9yYt3va9nlfyideS9R0RD6fKsi-K9iy-8016n4nVgO1OkZo57ZVXYSKIlk1co04xag3IxLYkK681x-ev1ol2Yf84ymsjeq1gU_R0oOBWEEFRoMaAkFnSUfcPYALg119M",
  "dq": "omfANRkXXAH8Bs_vYyqVCmiH_fQc7Ks6I3zTdE9ktroBCmKr3NN2LD8_9YfVtyudIkcJNKFfs4c2Jiuwe1jDWfos8UmNvGPtTsm9L8QwqtlACTMf4oW6U-cg2wCAcjWm6RXV8E6TW9O4hBiI2If-atMUs4IFX5camAnwIgNZBQ0",
  "qi": "SOo5c3v3rPtpX-PqMKkWizvx7vrDoVw1h7eJJXpLOSBLGL7Pqwb4dJD_vmvPsohKxr4P7hXFin1SWKYUD5DUYOAqZPXOhOA9hHFSbSH4Cbt-R_l_dJUUiAuylEu7RssF5y9eGo6-_jXMWzR-zugL-BOoZ2FUNHNQes1CnSgcgLE"
 },
 "sent": [
  [
   "SHA-1",
   null,
   "c0A5hYJ2oQpsS9SvsIeIx2G4AvOboSs+2YN3yK7gH2ZYI1uRIzWl7/vN2w6wO0qqz+Xh3CygeDbDqChdLAUonSR17XV71o7YSnepGZEcMNLAFhNEP7uHGdcoYY5cA1lcN6VFO5TbsqDetEgyjWV/ERRCkgfxcRbISyAM5uj6dqnXemULu1oBje3A5T6iOBCdKRrbyf+oUslQxdgJw+UtYWL+16Fr1v5TP9SZBIvp+s+6I4PNHZeYcU6ny/iPGx1vALl7FumR8YRD+oW8bb0J6XUvS3IQ9pq6ZdSRjrr+vqPIh6e7wmUvCaVh8OIxHREYCtFe/Xe0T4mV1RKeBXkRsg=="
  ],
  [
   "SHA-1",
   "a label",
   "OPBJW+2mFdklUWNPxexDwE3IGPXezsOtWowQPR/6882rhmIAXcaHsfAWYDdv5sMpV7+95w9TIQoAD20kGXNG1UG36E1eg12eS5RWqHjINpzU9iR3+JgYzbK9F0G/QFmoxL0ugEMD79Ue8+LugeW+5ckUmgeEmpEGfx0gnt9TJ4ez63tAVmGrfnkQIPtk6Ym0F2HAR6+0AApJQou+ZxDoeSA775ejMdg1oGiQK6O6XdngSURSKz/4fN9MwBkQm9zKwBOtHFbTMPgijBLcqCtbKN2ccLMVlD/+q55npAgrv5+lZnnME+Ymt3+MhiqpWayp3cj9WsOPvTyLeNxh/Rw1cQ=="
  ],
  [
   "SHA-256",
   null,
   "G2+pT7oQcW3WSBQ5XrCrvYRDiH6mvGztlVmN355gvj1129coDtQSJFnklcVd4gfynB9MZCe6pZG38d+nUaJO+M1UfQn2wctX0lRlq5/3yZAFhe3c5R9Be7/HT79qam/nA1laDmozuOQyHL+5dAljVoPQo1+s4VUlnPNdTG1df2JVaiVxKPV/jF2BesZxhIMLi1uu4ZIHoFyHtP1t5tJN1ktXR7RADh0CuEGbxC7bvvFUMsDYefI2bIVjJlqpR4qxwx7+Ku4wlKYZ8ifrB+SbKRwSQueZffF3wlWiPSObLZz68FOIkNHHR/xBq4WgQtifwVFRv89wbuVZnlQOOmGV8g=="
  ],
  [
   "SHA-256",
   "a label",
   "fsesCPcXFnzYOyB9Ech2mTlOMEwhvD0lboOdsR9dCnzSuaHa3Ef2LSeNfhICvM+Yvw2CWaSHTBy2cXosJ9YLyTsaHnhtu04reoftwB96YNOnp2vsU1mKAcE4SUHobafUQ1jjqbk+vSffSfeFiTWiTstv1mQv7wd0ohhk/WDoqPWQ43xh2v8+6QfXxGYEBvMBdSDAMTwo6eLb3LNhRCOgr+zkA/mWq/KsOO5TrjdCByjMQtr+4uJHuzkNktoVaxacSmf5KrtF5FloVX0tZUPijqvTD8jRcM/RLfbePP76qKOGDFDy9hetA+3ezCZsGBUaG7zPmNO6acmMVyBLiy8/zw=="
  ],
  [
   "SHA-384",
   null,
   "N43pfHZmTaHQnNoyYlbN9Wwh1T1m7GQ/QzVSxukXxiVPwjfW7RI241adGRda2STezyoalquAM7fxO/B/H5gTtStcJ5kvn4Eif+UGfWFjQOBWWcCmpIBmCipEuWZjGIRL5xXcxa+p/XM7klXJwpM+XDTFfwSYz7QbM89g3G0Lklpeh+Y6j6o0irZo4bdjAIBkIPHXm183/sn3tUhZ/db04H6dKgm8bFJog/XIOV8ryZrMhm1fge/ycgWHJ3/8BTW1QEtH8RyTKgagbr27tkjN5LWixR3YqPYvbm4TNsivLx6xxpUiszuxWrol8q+8ZSyLPoOx6o+91pV7fy5uknULAQ=="
  ],
  [
   "SHA-384",
   "a label",
   "lPViau7SHDVd7Or99u9aYzlu9CtaOoCvntPBLyjvTALEiXG7SHslxcOmfx31dWDSs7VdO5DmbXQVzoj4ML3NzADIGZ1myvwNNaaEcw0fYtAVPvlnq3bE5jv8NGfzlBg7zsFOjz+8GqBuz40cz/o8ulrE+XDp5haLDP5j32LWcHh8QMOOhz1UtGS14OaDUjf6SPvMakvbHsT1Kl8EL/FblmuN3iLCnfl0MFGp4eVnKSdB9NftKnvI9j0YaFzTlZZ1KO1fu73PH7t0MiVh2gbRSTzxWvcrZFoWhGQekU6EBW8obkBha8C8jJWJLOxijhOm242KupWAr6oxZr0L6ustdQ=="
  ],
  [
   "SHA-512",
   null,
   "GR9STnfYU2+kiRoqZJ9FI3umA7JzZC+LRO5d3bENA46ZBUZl/4vBLFUmrumBenwUeOGC4m8mp3ywkvD0l4180QC23eBRbyvalYyUuoO+1ttr1vX9+UIOR3jVSxfgmQmyufECkCge5hsrlI/7IanpHOLFJCRrCDgztf1eu2M0E5NDch05CDlBk2PgZzETGHJUpGeyW4Jrzg22BOMb7ct0c0LdWKLYV64fEVH1YGW9228EblS4Z2b3KM9eJV3Ez4hmyKLoZL+8CKWuBSnugZrLkkc9ZG/LY+rt9l7pu6FR1RRoahQ2YUP12Vbsvl+ox6Iwwl7lItTCnPbmB3kSM02fgQ=="
  ],
  [
   "SHA-512",
   "a label",
   "A3Y5bAbDA2x/oN/EAvF+xbJ1pyDnGyA61zlpehNtGPtbBUZz1ASVl0ZFNZsYMKm87muYLsh8XOIGRL+/TPsAqhplDLdiu+9mrJbT1rLrNvhSjT3Y3ElVmKpnYkxyrOyi8TSozwzV8q6lINQ0ZDndGoYhcYednbpjaK8yhKI4C338yQgwgwuXflxmMZ4jrlbB9ut/T8im/+NHHBHaGcaytMP2iNHImP+y+8NstreHhhxMe7Mu5yy/D/LUar3l4E2ypKeshdQZ3Nz8O+afa+3FXsUOOMPw2alIAMbbcNgYn5phTnUqnDQJiYHdiIg7D+rJmgDb8w3YlYiMsOmy+GnJlw=="
  ]
 ],
 "pairs": [
  [
   "X25519",
   {
    "kty": "OKP",
    "crv": "X25519",
    "x": "C2g24WxMsT-YLUXf_4fULCUF-B_Zb-HD17vszZuQynI",
    "d": "WCaIj0SJT-IaSZ0xbVwxahX_Vxb1nf7YYXKEu8wvOk4"
   },
   {
    "kty": "OKP",
    "crv": "X25519",
    "x": "jGS1VEPIiA3-x2b8sATaaecIMFKNeu15OifRL0BcCAc"
   }
  ],
  [
   {
    "name": "ECDH",
    "namedCurve": "P-256"
   },
   {
    "kty": "EC",
    "x": "DMwu51l047qAW7gkF0NV7Go3wiiR3Mml2JkJ8r_jNIQ",
    "y": "dYlBZtspAzosG8701OOW7goYKWVXa-QBbKAUY3ToVBQ",
    "crv": "P-256",
    "d": "nhjw4npNyfJ-tGt9xNghWAL-76RW2YRqjiiLt4-6QPM"
   },
   {
    "kty": "EC",
    "x": "VjJWUK4Gp2WWkUtD8YKJVOjZiSfhTKvL6FHGGBZq1mg",
    "y": "9_a8Eiq-Wzr6SeSpAkBsJYvRLCleoOVXn50XRPZIMNY",
    "crv": "P-256"
   }
  ],
  [
   {
    "name": "ECDH",
    "namedCurve": "P-384"
   },
   {
    "kty": "EC",
    "x": "yMEHyr8M8_bEjOQItlIEsC2tpQmtUdvnnaBfRTuyJjVOytaMly2GokCmoAxZkscj",
    "y": "XOMYnGddvQNuZxfJ8mlngyYS7wzbIUI0c-wqlykrOcEx94vPn_cTadZMu6vH4XeA",
    "crv": "P-384",
    "d": "DmKlLS0wy8OjbPftxRgYkt0mT2pET4N4dnytqutiaHfu7S3tMCRSeSZAwoPwtJ4C"
   },
   {
    "kty": "EC",
    "x": "7uLTJ_PONJovoNfWp30tg7GLzofzqzJvziZuZdHVttvQRG0SACsJyfkZMCpZDHR1",
    "y": "h_PaAsyw_JwIDkD32NP2fPlE0ZzUh5lYVoIGUPkeSt6V-J6rHxkDsNHvKstZ0FwO",
    "crv": "P-384"
   }
  ],
  [
   {
    "name": "ECDH",
    "namedCurve": "P-521"
   },
   {
    "kty": "EC",
    "x": "AJ5Kn42i6Pzu9W9DaQSs2-WFWJbRXqAHeuKjJ7uAeTbGUzLCGlfxN1lt9sgl65OJ9GpzRJu0a_9RyXw7rTxwvDOf",
    "y": "AfVzNVXYkyi7Bj0gt4MP8CS-FeIL1Xg53d0rbgyBu-OGOgshVZC9CbhK6Co1ub8Pb2OSaCOt1NTFYmVdvnYN9G00",
    "crv": "P-521",
    "d": "AaX9HBNw5D8lSdJSqnQhmScpTjgtNzxmsyRWWhz40JiBsoT5Vp1fnd3zg2uJuA7rr6jxujJWvSVY34geYmaNHLzL"
   },
   {
    "kty": "EC",
    "x": "AIWtwCb_o02WceRBy8gZyzPt28cxtiQeftwhMJL71WtIYRCp_Rzyb93_jeNtYlfPIpxwiiwSbstfzvKYgafCQ11X",
    "y": "AUwPZgfCJvztCToA_qigpoaWhS1u42KB05vr73bAf6dZV1Oi6a1ES6qIHlSm76DlPGMXvc1Cv_OiiJWPpQJViOgl",
    "crv": "P-521"
   }
  ]
 ]
};
for (const [hash, label, sent] of FIXTURE.sent) {
  const key = await s.importKey('jwk', FIXTURE.rsa, { name: 'RSA-OAEP', hash }, false, ['decrypt']);
  const open = (label) => s.decrypt({ name: 'RSA-OAEP', ...(label && { label: new TextEncoder().encode(label) }) }, key, Buffer.from(sent, 'base64'));
  results.push([hash, label, new TextDecoder().decode(await open(label)), await open('another').catch((e) => e.name)]);
}
for (const [algorithm, own, other] of FIXTURE.pairs) {
  const baseKey = await s.importKey('jwk', own, algorithm, false, ['deriveBits', 'deriveKey']);
  const publicKey = await s.importKey('jwk', other, algorithm, true, []);
  const name = algorithm.name ?? algorithm;
  const key = await s.deriveKey({ name, public: publicKey }, baseKey, { name: 'AES-CBC', length: 256 }, true, ['encrypt']);
  results.push([name, h(await s.deriveBits({ name, public: publicKey }, baseKey, null)), h(await s.exportKey('raw', key))]);
}
export default results;
