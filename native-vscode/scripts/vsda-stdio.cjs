'use strict';

const { createInterface } = require('node:readline');
const { randomUUID } = require('node:crypto');
const path = require('node:path');

const LIMIT = 16384;
const MAX_PENDING = 64;

// Persistent JSON-lines validator over inherited stdio; also supports the
// legacy single-handshake string protocol when the first line is a JSON string.
async function main() {
  const vsda = require(path.resolve(process.argv[2]));
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  const lines = input[Symbol.asyncIterator]();
  const validators = new Map();
  let signer;

  function getSigner() {
    if (!signer) signer = new vsda.signer();
    return signer;
  }

  async function readJson() {
    const { value, done } = await lines.next();
    if (done) return { done: true };
    if (value.length > LIMIT) throw new Error('invalid signer input');
    return { done: false, data: JSON.parse(value) };
  }

  try {
    const first = await readJson();
    if (first.done) return;

    if (typeof first.data === 'string') {
      if (!first.data.length) throw new Error('invalid signer input');
      const validator = new vsda.validator();
      const challenge = validator.createNewMessage(randomUUID());
      const signature = getSigner().sign(first.data);
      process.stdout.write(JSON.stringify({ challenge, signature }) + '\n');
      const second = await readJson();
      if (second.done || typeof second.data !== 'string' || !second.data.length) {
        throw new Error('invalid signer input');
      }
      process.exitCode = validator.validate(second.data) === 'ok' ? 0 : 1;
      return;
    }

    let current = first.data;
    while (true) {
      if (!current || typeof current !== 'object' || Array.isArray(current)) {
        throw new Error('invalid signer input');
      }
      if (current.op === 'sign') {
        if (typeof current.arg !== 'string' || !current.arg.length) {
          throw new Error('invalid signer input');
        }
        const validator = new vsda.validator();
        const challenge = validator.createNewMessage(randomUUID());
        const signature = getSigner().sign(current.arg);
        if (validators.size >= MAX_PENDING) {
          validators.delete(validators.keys().next().value);
        }
        validators.set(challenge, validator);
        process.stdout.write(JSON.stringify({ challenge, signature }) + '\n');
      } else if (current.op === 'validate') {
        if (
          typeof current.challenge !== 'string' ||
          !current.challenge.length ||
          typeof current.response !== 'string' ||
          !current.response.length
        ) {
          throw new Error('invalid signer input');
        }
        const validator = validators.get(current.challenge);
        validators.delete(current.challenge);
        const ok = validator ? validator.validate(current.response) === 'ok' : false;
        process.stdout.write(JSON.stringify({ ok }) + '\n');
      } else {
        throw new Error('invalid signer input');
      }
      const next = await readJson();
      if (next.done) return;
      current = next.data;
    }
  } finally {
    input.close();
    process.stdin.destroy();
  }
}

main().catch(() => { process.exitCode = 2; });
