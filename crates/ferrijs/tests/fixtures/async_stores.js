const {AsyncLocalStorage:A}=require('async_hooks');const http=require('http');const a=new A(),b=new A();const L=[];const l=(...x)=>L.push(x.map(String).join(' '));
 await (async()=>{await 0;a.enterWith('leak1')})();l('after inner enterWith',a.getStore());
 a.enterWith(undefined);await Promise.resolve().then(()=>{a.enterWith('leak2')});l('after then enterWith',a.getStore());
 a.enterWith(undefined);await (async()=>{a.enterWith('sync part')})();l('sync part of async',a.getStore());a.enterWith(undefined);
 await a.run('async',async()=>{await 1;l('1',a.getStore());await b.run('nested',async()=>{await 1;l('2',a.getStore(),b.getStore());});l('3',a.getStore(),b.getStore());await 0;l('4',a.getStore(),b.getStore())});l('5',a.getStore(),b.getStore());
 try{await a.run('thrower',async()=>{await 0;throw 1})}catch{l('6',a.getStore())}
 const p=new Promise(r=>a.run('resolver',()=>setTimeout(r,1)));await p;l('7',a.getStore());
 await a.run('x',async()=>{const q=new Promise(r=>a.run('inner',()=>r()));await q;l('8',a.getStore());await {then(r){l('9 thenable',a.getStore());r()}};l('10',a.getStore());for await(const v of (async function*(){yield 1;l('11 gen',a.getStore());yield 2})())l('12',v,a.getStore());});
 a.run('m',()=>queueMicrotask(()=>l('13',a.getStore())));a.run('t',()=>process.nextTick(()=>l('14',a.getStore())));a.run('i',()=>setImmediate(()=>l('15',a.getStore())));await new Promise(r=>setTimeout(r,5));
 const s=http.createServer((q,r)=>{l('srv',a.getStore());a.run('req',()=>{q.on('data',()=>{});q.on('end',()=>{l('req end',a.getStore());r.end('z')})})});await new Promise(r=>s.listen(0,'127.0.0.1',r));const ag=new http.Agent({maxSockets:1});
 const go=n=>new Promise(res=>a.run(n,()=>{const q=http.request({host:'127.0.0.1',port:s.address().port,agent:ag,method:'POST'},r=>{l(n,'response',a.getStore());r.on('data',()=>l(n,'data',a.getStore()));r.on('end',()=>{l(n,'end',a.getStore());res()})});q.end('body')}));
 await Promise.all([go('first'),go('second')]);s.close();
 const r=a.run('snap',()=>A.snapshot());l('16',r(()=>a.getStore()));l('17',A.bind(()=>a.getStore())(),a.run('ex',()=>a.exit(()=>a.getStore())));
 return L;
