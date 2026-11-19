'use strict';

const { createInterface } = require('node:readline');
const { randomUUID } = require('node:crypto');
const path = require('node:path');

// One handshake over inherited stdio; the parent must bound request sizes and lifetime.
async function main() {
  const vsda = require(path.resolve(process.argv[2]));
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  const lines = input[Symbol.asyncIterator]();
  async function readString() {
    const { value, done } = await lines.next();
    if (done || value.length > 16384) throw new Error('invalid signer input');
    const data = JSON.parse(value);
    if (typeof data !== 'string' || !data.length) throw new Error('invalid signer input');
    return data;
  }
  try {
    const peerChallenge = await readString();
    const validator = new vsda.validator();
    const challenge = validator.createNewMessage(randomUUID());
    const signature = new vsda.signer().sign(peerChallenge);
    process.stdout.write(JSON.stringify({ challenge, signature }) + '\n');
    process.exitCode = validator.validate(await readString()) === 'ok' ? 0 : 1;
  } finally {
    input.close();
    process.stdin.destroy();
  }
}

main().catch(() => { process.exitCode = 2; });
