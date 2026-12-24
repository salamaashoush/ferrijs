const EE = require('events'); const said = []; const { inspect } = require('util');
const code = (run) => { try { run(); return 'fine' } catch (e) { return [e.name, e.code, e.message] } };
const e = new EE(); const a = () => said.push('a'); const b = () => said.push('b');
e.on('x', a).once('x', b).prependListener('x', () => { said.push('first'); e.off('x', a) });
said.push(e.emit('x'), e.emit('x'), e.emit('none'), e.listenerCount('x'), e.eventNames().length);
said.push(code(() => e.emit('error', new RangeError('told'))), code(() => e.emit('error', { a: 1 })), code(() => e.on('x', 5)), code(() => e.setMaxListeners(-1)));
const old = {}; Object.setPrototypeOf(old, EE.prototype); EE.call(old); old.on('y', function (...args) { said.push([this === old, args]) }); old.emit('y', 1, 2);
class Sub extends EE { constructor() { super(); this.mine = 1 } } said.push(new Sub() instanceof EE, new Sub().constructor.name, inspect(new Sub(), { depth: -1 }));
const heard = new EE(); heard.on('newListener', (name, f) => said.push(['new', name, f === a])); heard.on('removeListener', (name, f) => said.push(['gone', name, f === a])); heard.once('z', a); heard.removeAllListeners('z'); heard.off('z', a);
const watched = new EE({ captureRejections: true }); watched.on('error', (error) => said.push(['caught', error.message])); watched.on('go', async () => { throw new Error('late') }); watched.emit('go');
setTimeout(() => { e.emit('later', 1, 2) }, 1); said.push(await EE.once(e, 'later'));
const stop = new AbortController(); const values = []; setTimeout(() => { e.emit('v', 1); e.emit('v', 2); stop.abort('why') }, 1);
try { for await (const value of EE.on(e, 'v', { signal: stop.signal })) values.push(value) } catch (error) { values.push([error.name, error.code, error.cause]) } said.push(values, e.listenerCount('v'), e.listenerCount('error'));
said.push(await EE.once(e, 'never', { signal: AbortSignal.abort() }).catch((error) => error.name));
const target = new EventTarget(); target.addEventListener('t', a); said.push(EE.getEventListeners(target, 't').length, EE.getMaxListeners(target)); EE.setMaxListeners(3, target); said.push(EE.getMaxListeners(target));
const named = new EE.EventEmitterAsyncResource({ name: 'Q' }); named.on('n', () => said.push(require('async_hooks').executionAsyncId() === named.asyncId)); named.emit('n');
return said
