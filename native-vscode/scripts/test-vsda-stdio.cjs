const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { randomUUID } = require('node:crypto');
const { createInterface } = require('node:readline');
const { once } = require('node:events');
const path = require('node:path');

const addon = path.resolve(process.argv[2]);
const vsda = require(addon);
const adapter = path.join(__dirname, 'vsda-stdio.cjs');

async function handshake(valid) {
  const child = spawn(process.execPath, [adapter, addon], {stdio: ['pipe', 'pipe', 'inherit']});
  const exited = once(child, 'exit');
  const replies = createInterface({input: child.stdout})[Symbol.asyncIterator]();
  const timer = setTimeout(() => child.kill(), 5000);
  child.stdin.on('error', err => { if (err.code !== 'EPIPE') throw err; });
  try {
    const client = new vsda.validator();
    child.stdin.write(JSON.stringify(client.createNewMessage(randomUUID())) + '\n');
    const reply = await replies.next();
    assert.equal(reply.done, false, 'adapter must send the challenge and its signature');
    const {challenge, signature} = JSON.parse(reply.value);
    assert.equal(client.validate(signature), 'ok');
    const signed = new vsda.signer().sign(valid ? challenge : client.createNewMessage(randomUUID()));
    child.stdin.end(JSON.stringify(signed) + '\n');
    assert.equal((await exited)[0], valid ? 0 : 1);
  } finally {
    clearTimeout(timer);
    child.kill();
    await exited;
  }
}

(async () => {
  await handshake(true);
  await handshake(false);
  console.log('stdio: official challenge accepted; unrelated signature rejected');
})().catch(err => { console.error(err); process.exitCode = 1; });
