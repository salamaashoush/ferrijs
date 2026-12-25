const {AsyncLocalStorage:A}=require('async_hooks');const a=new A();const L=[];const go=async(n,f)=>{for(let i=0;i<4;i++){L.push(n+i);await f(i)}};
const all=()=>Promise.all([go('a',()=>1),go('b',()=>Promise.resolve()),go('c',async()=>{}),go('d',()=>({then(r){r()}})),go('e',()=>Promise.reject().catch(()=>{})),go('f',async()=>{await 0}),(async()=>{for(let i=0;i<4;i++){L.push('g'+i);await null}})(),(async()=>{let p=Promise.resolve();for(let i=0;i<4;i++)p=p.then(()=>L.push('t'+i));await p})()]);
await all();L.push('|');await a.run(1,all);
const lost=[];process.on('unhandledRejection',(error)=>lost.push(error));
const q=Promise.reject('shown');require('util').inspect(q);require('util').isDeepStrictEqual(q,Promise.resolve());
a.run(3,()=>{(async()=>{throw 'thrown'})()});await new Promise((go)=>setTimeout(go,5));
class S extends Promise{}
return [L.join(' '),lost,q.constructor===Promise,new S(()=>{}).constructor===S,S.resolve(1) instanceof S,require('util').inspect(Promise.resolve(1))];
