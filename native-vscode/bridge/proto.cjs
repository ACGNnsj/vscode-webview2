'use strict';
// VS Code PersistentProtocol framing (13-byte header) + channel serialize format.
// Frame: u8 type | u32be id | u32be ack | u32be len | payload. Types: 1=Regular 2=Control.
// Channel values: tag u8 (0=undef 1=str 2=buf 3=vsbuf 4=array 5=object 6=int) + VQL len + bytes.
function readVQL(buf, pos) { let v = 0, s = 0; while (true) { const b = buf[pos++]; v |= (b & 127) << s; s += 7; if (!(b & 128)) break; } return [v, pos]; }
function writeVQL(v) { const out = []; do { let b = v & 127; v = v >>> 7; if (v) b |= 128; out.push(b); } while (v); return Buffer.from(out); }
function deser(buf, pos) {
  const t = buf[pos++];
  if (t === 0) return [undefined, pos];
  if (t === 1 || t === 2 || t === 3) { const r = readVQL(buf, pos); const n = r[0]; pos = r[1]; const s = buf.slice(pos, pos + n); return [t === 1 ? s.toString('utf8') : s, pos + n]; }
  if (t === 4) { let r = readVQL(buf, pos); const n = r[0]; pos = r[1]; const a = []; for (let i = 0; i < n; i++) { const q = deser(buf, pos); pos = q[1]; a.push(q[0]); } return [a, pos]; }
  if (t === 5) { const r = readVQL(buf, pos); const n = r[0]; pos = r[1]; return [JSON.parse(buf.slice(pos, pos + n).toString('utf8')), pos + n]; }
  if (t === 6) { return readVQL(buf, pos); }
  throw new Error('bad tag ' + t);
}
function ser(buf, v) {
  if (typeof v === 'undefined') { buf.push(Buffer.from([0])); }
  else if (typeof v === 'string') { const b = Buffer.from(v, 'utf8'); buf.push(Buffer.from([1]), writeVQL(b.length), b); }
  else if (Buffer.isBuffer(v)) { buf.push(Buffer.from([2]), writeVQL(v.length), v); }
  else if (Array.isArray(v)) { buf.push(Buffer.from([4]), writeVQL(v.length)); v.forEach(e => ser(buf, e)); }
  else if (typeof v === 'number' && (v | 0) === v) { buf.push(Buffer.from([6]), writeVQL(v >>> 0)); }
  else { const b = Buffer.from(JSON.stringify(v), 'utf8'); buf.push(Buffer.from([5]), writeVQL(b.length), b); }
}
function serTop(v) { const b = []; ser(b, v); return Buffer.concat(b); }
function parseFrame(buf) {
  if (buf.length < 13) return null;
  const len = buf.readUInt32BE(9);
  if (len > 33554432 || buf.length < 13 + len) return null;
  return { type: buf[0], id: buf.readUInt32BE(1), ack: buf.readUInt32BE(5), payload: buf.slice(13, 13 + len) };
}
function frame(type, id, ack, payload) {
  const h = Buffer.alloc(13);
  h[0] = type; h.writeUInt32BE(id, 1); h.writeUInt32BE(ack, 5); h.writeUInt32BE(payload.length, 9);
  return Buffer.concat([h, payload]);
}
function controlFrame(obj) {
  return frame(2, 0, 0, Buffer.from(JSON.stringify(obj), 'utf8'));
}
function parseChannel(payload) {
  const h = deser(payload, 0);
  let b = [undefined, h[1]];
  if (h[1] < payload.length) b = deser(payload, h[1]);
  return { header: h[0], body: b[0] };
}
function buildResponse(id, data) {
  return Buffer.concat([serTop([201, id]), serTop(data)]);
}
module.exports = { readVQL, writeVQL, deser, serTop, parseFrame, frame, controlFrame, parseChannel, buildResponse };
